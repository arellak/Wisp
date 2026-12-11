# Research: Docker Desktop data layout and migration (#55)

Status: research spike, 2026-12-11. Feeds #57 (migration), related to #12, #31, #29.

Facts about the owner's machine were gathered **read-only**: Docker Desktop (DD) was not started, its WSL distros were not started or touched, and no VHDX was mounted. Secrets are redacted. Statements marked **(unverified)** come from forum posts or memory and must be checked by the #57 test plan before code depends on them.

## TL;DR / recommendation

| Topic | Decision |
|---|---|
| Path A (DD engine running, copy through its API) | **MVP.** The only supported path in #57. |
| Path B (DD stopped, read its disk) | **Later** (post-1.0), only as an "offline rescue" built as *snapshot + temporary engine + the Path A pipeline*. **Never** merge DD's `overlay2`/image DB files directly into Wisp's live data-root. |
| Container recreation | **MVP as opt-in, default off.** Recreate standalone (non-compose) containers as *created, not started*, from a diff of inspect data against the image config. Compose projects are listed, and the user runs `docker compose up -d`. |
| Settings | Copy a small allowlist of `daemon.json` keys. Switch `credsStore` from `desktop` to `wincred`, and check with `list` whether logins survived (they probably do). Add and select the `wisp` context. Leave DD's contexts alone. |
| Detection | Detect by files and registry, **not** by version number. Layouts overlap across versions, and DD can migrate the layout itself on its next start. |

Main risks for #57:
1. DD 4.100.x switched installs to the containerd image store on update and *hid* the existing images. **Do not let the user update DD before migrating.** Wisp's wizard must warn about this.
2. Path A needs DD running, and that always writes to DD's VHDX. The #57 acceptance check "DD data unchanged (VHDX size and mtime)" cannot hold for Path A. Replace it with "DD's image, volume and container lists and the volume checksums are the same before and after".

## 1. Findings on the owner's machine (2026-12-11)

| Item | Value |
|---|---|
| DD version | **4.26.1** (build 131620, December 2023). It has never been updated: `versions.json` shows dismissed update offers from 4.27.2 to 4.99.0. |
| Registry | `HKLM\SOFTWARE\Docker Inc.\Docker\1.0`: `HumanVersion=4.26.1`, `Version=131620`, `AppPath`, `BinPath`. **The key `HKLM\SOFTWARE\Docker Inc.\Docker Desktop`, named in #55, does not exist.** DD 4.48 removed the `...\Docker\1.0` key. |
| Uninstall key | `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Docker Desktop`: `DisplayVersion=4.26.1`, `InstallLocation=C:\Program Files\Docker\Docker`. There is no HKCU (per-user) entry. |
| Binaries | `Docker Desktop.exe` and `com.docker.backend.exe` have version 4.26.1.131620. The `docker.exe` client is 24.0.7, API 1.43, and has no PE version info. Plugins are in `C:\Program Files\Docker\cli-plugins` (buildx, compose, dev, extension, feedback, init, sbom, scan, scout). |
| Engine | Docker Engine **24.0.7**, `graphdriver=overlay2`, from `%LOCALAPPDATA%\Docker\log\vm\dockerd.log`. `useContainerdSnapshotter=false`. |
| Backend | WSL 2 (`wslEngineEnabled=true`). Legacy **dual-distro** layout. |
| Settings file | `%APPDATA%\Docker\settings.json` (camelCase keys, `settingsVersion=35`). There is no `settings-store.json`, which only appears in 4.35 and later. |
| WSL distros (Lxss) | `docker-desktop` with `BasePath=C:\Users\<user>\AppData\Local\Docker\wsl\distro`, and `docker-desktop-data` with `BasePath=\\?\C:\Users\<user>\AppData\Local\Docker\wsl\data`. Both have `VhdFileName=ext4.vhdx`, `Version=2`, `Flags=15`, `State=1`. **`docker-desktop-data` is the default WSL distro**, and they are the only two distros registered. |
| Data disk | `%LOCALAPPDATA%\Docker\wsl\data\ext4.vhdx`: **28,620,881,920 B (26.7 GiB)**. `diskSizeMiB=65536`. The VHDX never shrinks by itself, so this is an upper bound for the migratable data. |
| OS disk | `%LOCALAPPDATA%\Docker\wsl\distro\ext4.vhdx`: 131 MB. It holds no user data. |
| Not present | `wsl\disk\docker_data.vhdx`, `wsl\main\`, `%ProgramData%\DockerDesktop\vm-data\DockerDesktop.vhdx`. `dataFolder` points to the Hyper-V default, which is unused. `customWslDistroDir=""`. |
| Resources | `memoryMiB=2048`, `cpus=12`, `swapMiB=1024`. In WSL mode DD ignores these, and WSL's `.wslconfig` applies (none exists on this machine). |
| `daemon.json` | `%USERPROFILE%\.docker\daemon.json`: `builder.gc = {enabled: true, defaultKeepStorage: "20GB"}`, `experimental: false`. |
| `config.json` | `auths: {}`, `credsStore: "desktop"`, `currentContext: "default"`, `plugins["-x-cli-hints"]`. There is no `cliPluginsExtraDirs` or `credHelpers`. |
| Contexts | One context in `contexts/meta`: `desktop-linux`, with host `npipe:////./pipe/dockerDesktopLinuxEngine`. `default` is implicit (`docker_engine`). |
| Credentials | `docker-credential-desktop.exe list` and `docker-credential-wincred.exe list` both return `{}`. Credential Manager has no Docker targets. **There are no registry logins to lose.** |
| Proxy | `proxyHttpMode=system`. There are no manual proxy overrides. |
| Last DD run | DD ran until 2026-12-11 06:25 UTC. The backend log shows a clean shutdown, which also rewrote `config.json` and the context `meta.json`. That explains the VHDX mtime of 07:26 local time. |
| Host | WSL 3.0.5.0, kernel 6.18.58.1-1, Windows 10.0.26300. C: has about 121.8 GB free. |
| Named pipes DD serves | Found in the backend log: `docker_engine`, `dockerDesktopLinuxEngine`, `dockerDesktopEngine`, `dockerDesktopWindowsEngine`, `docker_cli`, `dockerBackendV2`, `dockerLifecycleServer`, `dockerControlInit`, `dockerWindowsAPIProxyControl`. |

Image, volume and container counts could not be read offline. DD's `volume-contents.log` holds a truncated `GET /volumes` response, which shows several anonymous volumes (64-hex names) but no full list. The counts come from step 1 of the test plan, with DD running.

Other observations:
- `settings.json` lists `integratedWslDistros: ["Ubuntu","Neon"]`, but neither distro is registered any more. Expect stale settings in the wild.
- DD leaves zero-byte temp files next to `config.json` (`config.json3832841426`) and `.tmp-meta.json*` files in the context dir. Parsers must only read exact file names.
- An `.lxss` `BasePath` can carry the `\\?\` prefix. Normalize it before comparing paths.

## 2. Layout history (Windows)

Sources: the DD release notes and forum reports. Engine versions are the first DD release that shipped them.

| DD version (date) | Change relevant to migration |
|---|---|
| ≤ 4.29 | **Dual distro.** `docker-desktop` (OS) is at `%LOCALAPPDATA%\Docker\wsl\distro\ext4.vhdx`, and `docker-desktop-data` at `%LOCALAPPDATA%\Docker\wsl\data\ext4.vhdx`. The data-root inside the data distro is reported as `/version-pack-data/community/docker`, older installs used `/data/docker` **(unverified)**. Settings are in `settings.json` (camelCase). Hyper-V installs use `%ProgramData%\DockerDesktop\vm-data\DockerDesktop.vhdx`. |
| 4.21 (2023-06-29) | Installer flags `--wsl-default-data-root` and `--hyper-v-default-data-root` add custom disk roots. |
| 4.26.1 (2023-12) | **The owner's version.** Engine 24.0.7, API 1.43. |
| 4.27 (2024-01-25) | Engine 25. |
| 4.29 (2024-04-08) | Engine 26. |
| 4.30 (2024-05-06) | Experimental "simplified provisioning" for WSL2, without `docker-desktop-data`. The data moves to `...\wsl\disk\docker_data.vhdx`, attached to `docker-desktop`. |
| 4.32 (2024-07-04) | Engine 27. On WSL2, **Disk image location** (Settings → Resources → Advanced) can move data to another drive. |
| 4.34 (2024-08-29) | **Fresh installs use the containerd image store.** Automatic disk reclamation with a managed VHDX. An empty `credsStore` is no longer reset to `desktop`. |
| 4.35 (2024-10-24) | `settings.json` is renamed to **`settings-store.json`** (PascalCase keys, e.g. `UseWindowsContainers`). |
| 4.36 (2024-11-18) | Existing WSL2 installs are "automatically migrated to a unified single-distribution architecture". The OS disk is at `...\wsl\main\ext4.vhdx` and the data at `...\wsl\disk\docker_data.vhdx`. Inside the VM the data-root is reported as `/mnt/docker-desktop-disk/data/docker` **(unverified)**. |
| 4.37 (2024-12-12) | Single-distro mode on Windows ARM. |
| 4.39 (2025-03-05) | Engine 28. |
| 4.44.1 (2025-08-13) | Fix for volumes and containers missing after an upgrade "from the legacy `version-pack-data` layout". The legacy layout was still being met in 2025. |
| 4.48 (2025-10-09) | `HKLM\SOFTWARE\Docker Inc.\Docker\1.0` is **removed**. Docker says to find the install through `docker.exe` on PATH. |
| 4.52 (2025-11-20) | Engine 29. Upstream, fresh Engine 29 installs default to the containerd image store, and graph drivers are deprecated. |
| 4.72 (2026-05-06) | New installs can choose a **per-user** (beta) or an all-users install. |
| 4.75 (2026-05-26) | WSL integration with the default distro is disabled by default. |
| 4.83 (2026-07-20) | `install --user` migrates a per-machine install to per-user in place. |
| 4.95 (2026-10-12) | Fix: the installer deleted the WSL data disk when the data root was inside the install dir. |
| **4.100 (2026-11-19)** | **Monodistro is the default, and "legacy dual-distro setups" are migrated on the next start.** Updates switched installs that never set the containerd store *to* it, which **hid existing images and containers**. New Docker VMM installs use `DockerDesktop.raw` instead of a VHDX. |
| 4.101 (2026-11-30) | Fixes the hidden-images problem from 4.100. Engine 29.10.1. |

The notes for 4.36 and 4.100 both describe migrating dual-distro setups to a single distro. Treat **both layouts as possible on any version ≥ 4.30**, and decide by what is on disk.

Other backends:
- Hyper-V: `<DataFolder>\DockerDesktop.vhdx`, default `%ProgramData%\DockerDesktop\vm-data`.
- Docker VMM: `%LOCALAPPDATA%\Docker\vm-data\DockerDesktop.vhdx`, or `.raw` from 4.100.

## 3. Detection algorithm

```text
fn detect_docker_desktop() -> DdDetection:
  # 1. Install and version (no single source survives all versions)
  install = first_some(
      uninstall_key(HKLM, "Docker Desktop"),       # DisplayVersion, InstallLocation
      uninstall_key(HKCU, "Docker Desktop"),       # per-user installs (>= 4.72)
      reg(HKLM, "SOFTWARE\Docker Inc.\Docker\1.0") # <= 4.47 only: HumanVersion, AppPath
  )
  exe = install.location / "Docker Desktop.exe"   # file ProductVersion as a cross-check
  if none and which("docker.exe") is under ".../Docker/resources/bin": infer install dir
  version = semver(install.DisplayVersion ?: exe.ProductVersion ?: versions.json.appVersion)

  # 2. Settings (parse keys case-insensitively: camelCase <= 4.34, PascalCase >= 4.35)
  settings = read_json(%APPDATA%\Docker\settings-store.json)
          ?: read_json(%APPDATA%\Docker\settings.json)
          ?: {}                                    # strip a UTF-8 BOM before parsing
  wsl       = settings.WslEngineEnabled ?: true
  win_mode  = settings.UseWindowsContainers ?: false
  containerd_store = settings.UseContainerdSnapshotter   # null means the version default (fresh >= 4.34)
  custom_wsl_dir   = nonempty(settings.CustomWslDistroDir)
  data_folder      = nonempty(settings.DataFolder)

  # 3. Backend and data disk (decide by files on disk, not by version)
  lxss = HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss\* (DistributionName, BasePath, VhdFileName)
  if wsl:
      data_distro = lxss["docker-desktop-data"]
      root = custom_wsl_dir ?: %LOCALAPPDATA%\Docker\wsl
      candidates = [
        normalize(data_distro.BasePath)/data_distro.VhdFileName  -> layout=DualDistro,
        root\disk\docker_data.vhdx                               -> layout=MonoDistro,
        root\DockerDesktopWSL\disk\docker_data.vhdx              -> layout=MonoDistro (moved disk, unverified),
      ]
      data_disk = first existing candidate; if several exist, report all and pick the newest mtime
      os_disk   = lxss["docker-desktop"] BasePath\ext4.vhdx or root\main\ext4.vhdx
  else:
      backend = HyperV or DockerVMM (DockerVMM if %LOCALAPPDATA%\Docker\vm-data exists)
      data_disk = (data_folder ?: %ProgramData%\DockerDesktop\vm-data)\DockerDesktop.vhdx
               or %LOCALAPPDATA%\Docker\vm-data\DockerDesktop.{vhdx,raw}
  disk_bytes = file_size(data_disk)               # upper bound for the size estimate while DD is stopped

  # 4. Running state
  running_procs = processes "Docker Desktop.exe", "com.docker.backend.exe"
  pipe = \\.\pipe\dockerDesktopLinuxEngine exists ? that : (\\.\pipe\docker_engine exists ? that : none)
  if pipe:
      ping = GET /_ping ; info = GET /info
      is_dd = is_docker_desktop(info.OperatingSystem) and info.OSType == "linux"
              and pipe is not Wisp's own (wispd may serve docker_engine, ADR-006)
      engine = {info.ServerVersion, ApiVersion, info.Driver, info.DockerRootDir, info.ID,
                containerd_store = info.DriverStatus has "driver-type io.containerd.snapshotter.v1"}
      sizes  = GET /system/df    # images, volumes, containers, build cache

  # 5. Client side
  config   = %USERPROFILE%\.docker\config.json  (or $DOCKER_CONFIG)
  contexts = for d in config_dir\contexts\meta\*: read meta.json (Name, Endpoints.docker.Host)
  daemon   = %USERPROFILE%\.docker\daemon.json    # Linux engine (WSL and Hyper-V)
             %ProgramData%\Docker\config\daemon.json  # Windows containers engine only

  warnings:
    - version < latest and the user may update: "Migrate before updating Docker Desktop" (4.100 hazard)
    - layout == DualDistro and version >= 4.30: DD will convert the layout on its next start
    - docker-desktop-data is the default WSL distro (#12)
    - containerd_store differs from Wisp's store: image IDs differ, and multi-platform rules apply
```

## 4. Talking to DD's engine

- Use `npipe:////./pipe/dockerDesktopLinuxEngine`. This is the `desktop-linux` context, and it always reaches the Linux engine. `docker_engine` reaches the Windows engine when DD is in Windows-containers mode, and Wisp may serve `docker_engine` itself (#7). Fall back to `docker_engine` only when `/info` confirms a Docker Desktop operating system and `OSType == "linux"`.
- The Linux engine can report `Docker Desktop` or the same name followed by a parenthesized qualifier. Engine 24.0.7 (API 1.43) reported `Docker Desktop (containerized)` in [#103](https://github.com/arellak/Wisp/issues/103). A name like `Docker Desktop Clone` is a different engine. The Linux check remains separate.
- `dockerDesktopEngine` and `dockerDesktopWindowsEngine` also exist. The `docker_cli` and `dockerBackend*` pipes are DD's private control APIs. **Do not use them.**
- Use bollard `Docker::connect_with_named_pipe(...)` and negotiate the API version. The owner's engine is API 1.43, so the code must not depend on newer parameters (`platform` on `/images/get` and `/images/load` needs API ≥ 1.48, `manifests` on `/images/json` needs ≥ 1.47).
- Starting DD: by default, ask the user to start it. With consent, Wisp can launch `"<install>\Docker Desktop.exe"` and poll `/_ping` for up to about 3 minutes. Never start an outdated DD *through its updater*.
- DD rewrites `config.json` (`credsStore`, `currentContext`) and the `desktop-linux` context on start and on shutdown. That was seen on this machine today. **Apply settings migration only after DD has stopped**, and have `wisp doctor` re-check (#12).
- DD and Wisp run in the same WSL2 utility VM, so both engines share its RAM. Before starting containers on Wisp, ask the user to quit DD to avoid port and RAM conflicts.

## 5. Path A procedure (MVP)

### 5.0 Preflight
1. Detect (section 3). Connect to DD and to Wisp (`\\.\pipe\wisp_engine`). A run that writes takes the exclusive lock `migration\migrate.lock` first; a second `wisp migrate` refuses to start (`--dry-run` takes no lock). The state file is keyed by both engine IDs: if it names another source or another target (Wisp after a reset), the run refuses and asks for `--fresh`. `--fresh` does not read the file at all, so a damaged state does not block it.
2. Inventory:
   - `GET /images/json` (top-level only), `GET /volumes`, `GET /containers/json?all=1`, `GET /networks`, and `GET /system/df` for sizes (on API ≥ 1.42 `?type=volume` and `type=image` make it faster).
3. Classify:
   - Dangling images (no `RepoTags`, or `<none>:<none>`).
   - Anonymous volumes (64-hex names, `com.docker.volume.anonymous` label on newer engines).
   - Compose resources (`com.docker.compose.*` labels).
   - DD system objects: extensions (`com.docker.desktop.extension*` labels, `docker/desktop-*` images), and Kubernetes (`io.kubernetes.*`, `k8s_*` containers). Skip these by default.
4. Default selection:
   - All tagged images.
   - All named volumes.
   - Anonymous volumes only if a selected container references them.
   - Containers: none (opt-in).
5. Space check: free space on the drive of `%LOCALAPPDATA%\Wisp` must be at least 1.2 × (selected image `Size` deduplicated by `SharedSize`, plus volume `UsageData.Size`). Wisp's ext4.vhdx grows on the same drive.
6. Warn if a selected volume is used by a *running* DD container (the copy can be inconsistent, e.g. databases). Offer to stop those containers. This is the only change to DD's state, and it needs explicit consent.

### 5.1 State file (resumable)
`<data dir>\migration\state.json`, as implemented in `crates/wisp-migrate/src/state.rs`. It is written after every item transition to a temporary file named after the process and a counter, then renamed over the state. Only the run that holds `migrate.lock` writes it.
```json
{
  "schema": 2,
  "source_engine_id": "<DD /info ID>",
  "target_engine_id": "<Wisp /info ID>",
  "images": {
    "sha256:<source id>": {"status": "done", "refs": ["postgres:16"], "bytes": 0,
                           "target_id": "sha256:<id on Wisp>"}
  },
  "volumes": {
    "pgdata": {"status": "in_progress", "created_by_migration": true,
               "target_created_at": "2026-12-11T10:00:00Z", "bytes": 0,
               "manifest": "<digest>", "error": null}
  }
}
```
Statuses are `in_progress`, `done` and `failed` (with `error`). Skipped items are not recorded. On resume:
- Helper containers are found by the `dev.wisp.migration` label and removed at the start of every run and on Ctrl+C; their IDs are not stored.
- A volume is removed and copied again **only if** `created_by_migration` is true **and** the target volume's `CreatedAt` still equals `target_created_at`. A volume the user removed and recreated under the same name is therefore left alone without `--overwrite`.
- `target_id` lets a containerd-store source recognize an image it loaded earlier, whose ID differs on Wisp.
- A schema-1 file (written before GH-95) is refused as damaged; `--fresh` starts over.

### 5.2 Images
1. Skip rule, per source image:
   - Same store type on both sides (overlay2 → overlay2, the owner's case): skip if `GET /images/{id}/json` succeeds on Wisp. The ID is the config digest, so it is identical on both engines. Re-tag missing `RepoTags` with `POST /images/{id}/tag`.
   - Source uses the containerd store: its `Id` is the manifest/index digest and does not match Wisp's graphdriver ID. An image on Wisp counts as the same if its `RepoDigests` intersect the source's or its ID is the `target_id` an earlier run recorded. Skip if every `RepoTag` is on such an image. Otherwise load it.
   - A tag the target already gives to **another** image is never moved without `--overwrite`, because `/images/load` and `/images/{id}/tag` move tags silently. The plan skips such images (`tag_taken`), and the run checks every tag on the target again right before the load or tag request, in case it appeared after the plan.
2. One image per request (batching is a later optimization):
   - Request: `GET /images/get?names=<tag1>&names=<tag2>...` with all tags of one image, or the ID for an untagged image.
   - On a containerd-store source with API ≥ 1.48, add `&platform={"os":"linux","architecture":"<Wisp's arch>"}`. Below 1.48 the parameter does not exist, the plan warns, and multi-platform images whose other platforms are not local can fail with "content digest not found".
3. Stream:
   - Pipe the response body straight into `POST /images/load?quiet=1` on Wisp (`Content-Type: application/x-tar`). Nothing is written to a Windows temp file, so memory use stays constant.
   - Parse the JSON message stream. Any `errorDetail` fails the image.
   - Check afterwards that every requested name resolves on Wisp to the source's image: by ID when both stores use config digests, else by `RootFS.Layers` and `Created` from `GET /images/{name}/json` on both sides. A tag that existed before the load and still names another image fails the check. An untagged image from a containerd source is found through the `Loaded image ID:` line.
4. Progress is bytes streamed against the image's `Size` (an upper bound).
5. Bollard: use `export_images` and `import_image_stream`. Bollard's timeout covers the time until the response headers arrive, and `/images/load` answers only after the whole upload, so these calls use a timeout of days (#57).
6. Speed, measured by #57 between two Wisp test engines (release build, both capped at 1 GiB, same WSL VM, one image per request, `crates/wisp-cli/tests/migrate_wsl.rs`). Docker Desktop itself is not measured yet.
   - Images: 289 MB (alpine, busybox, hello-world and a 256 MiB random layer) at **24–30 MB/s**, export, load and the ID check included. So 20 GB takes about 12–14 min; the 80–250 MB/s estimate did not hold.
   - Volumes: a 384 MiB volume at **72 MB/s**, including the read-back and checksum comparison. Small volumes are dominated by the helper containers (about 1 s per volume).
   - Rerun after GH-95 (2026-12-11, same setup, while other builds loaded the machine): images 26.1 MB/s; the 64 MiB volume with 500 small files 29.1 MB/s and the resumed 384 MiB volume 44.6 MB/s, both including the extra target inspection and the read-back. The manifest no longer keeps a line per file, so verification memory is constant.
   - Both ends are bound by tar creation and sha256 over uncompressed layers. Data crosses VM → host → VM, both engines in the same WSL VM. Batching several images per request and finding the bottleneck between export and load are follow-ups.
   - A later optimization is a direct in-VM socket path. DD exposes sockets to integrated distros under `/mnt/wsl/docker-desktop/...` **(unverified)**.

### 5.3 Volumes
No process runs inside either engine. The `archive` endpoints work on *created, never started* containers, and the daemon mounts the volumes for the copy (unverified for volume paths, see T5).

1. Create the target volume:
   - `GET /volumes/{name}` on Wisp **right before** `POST /volumes/create`, because creating an existing volume succeeds and would hand over a volume the user made after the plan. If it exists, the volume is skipped unless `--overwrite` (remove, then create) or a resume of a volume this migration created (same `CreatedAt`, see 5.1).
   - `POST /volumes/create {Name, Driver, DriverOpts: Options, Labels}` on Wisp, with the same name and labels, unchanged. Compose reuses a volume only when its `com.docker.compose.project` and `com.docker.compose.volume` labels match. Its `CreatedAt` goes into the state file.
   - Wisp adds no labels of its own; ownership is tracked in the state file.
   - Non-`local` drivers: skipped with the reason.
   - `local` volumes with `type`/`o`/`device` options are bind- or NFS-backed. The MVP skips them with the reason "create it on Wisp by hand". Recreating them with translated DD host paths (`/run/desktop/mnt/host/c/...` and `/host_mnt/c/...` become `/mnt/c/...`) is a follow-up.
2. Source helper on DD:
   - `POST /containers/create` (random name) with:
     - `Image`: an image DD already has, the smallest one without `Config.Volumes`. If every image declares `VOLUME`s, the smallest one, with each of those paths covered by `HostConfig.Tmpfs`, so moby creates no anonymous volume (moby skips image volumes whose path has a mount or a tmpfs).
     - **Nothing is ever imported into DD.** If DD has no image at all, its volumes are skipped with the reason `no_source_image` and the hint to pull any small image there. No read-only alternative exists: every archive read needs a container, and a container needs a local image. Streaming an image from Wisp into DD would change DD's image list.
     - `Entrypoint: ["/wisp-none"]`
     - `Labels: {"dev.wisp.migration": "<runId>"}`
     - `HostConfig.Mounts: [{Type: "volume", Source: <name>, Target: "/wisp-vol", ReadOnly: true, VolumeOptions: {NoCopy: true}}]`
     - `NetworkDisabled: true`, `NetworkMode: "none"`
   - Never start it.
3. Target helper on Wisp: the same create body with a writable mount at the **same** target `/wisp-vol`, from an image Wisp has without `VOLUME`s, else from an empty image imported for this run (`wisp-migrate-helper:run-<runId>`, labelled, removed afterwards).
4. Stream `GET /containers/{src}/archive?path=/wisp-vol` (DD) into `PUT /containers/{dst}/archive?path=/&noOverwriteDirNonDir=true` (Wisp).
   - Tar entries are named `wisp-vol/...`, so extracting at `/` lands inside the target mount. No headers are rewritten.
   - Do **not** set `copyUIDGID`. With it, the daemon chowns everything to the container user. Without it, the tar's numeric owners and modes are kept, including the volume root (e.g. postgres `999:999 0700`).
   - While streaming, `wisp migrate` tees the tar through a parser (`tar` crate). It counts entries and regular-file bytes and hashes one line per entry: `path, type, mode, uid:gid, size, link target, device major:minor, xattrs (all SCHILY.xattr.* PAX records, so security.capability), sha256(content)`.
   - The entry hashes are added up as 256-bit numbers, so the manifest does not depend on entry order and needs constant memory, whatever the file count.
5. Verify: `GET /containers/{dst}/archive?path=/wisp-vol` on Wisp, compute the same manifest, and compare. This is the #57 checksum criterion, done in Rust without any tool in the images.
6. Clean up: `DELETE /containers/{id}?v=1&force=1` on both sides.
   - `v=1` removes only volumes whose mount spec has no source, i.e. the anonymous volumes the container itself caused (`daemon.removeMountPoints` skips `m.Spec.Source != ""`). The copied volume is always mounted by name, so it stays, also when it is a 64-hex anonymous volume selected with `--include-anonymous`. `v=0` left an anonymous volume per helper whenever the image declared a `VOLUME` (GH-95). The WSL test checks both behaviors on the engine before it relies on them.
7. What is lost:
   - xattrs other than `security.capability`, ACLs, sockets, and sparseness. Sparse files are expanded.
   - Hardlinks, symlinks, device nodes, and mtimes are kept.
   - These are acceptable for the MVP. Document them in #62.

### 5.4 Networks
Migrate only user-created, non-compose networks that a selected container uses. Use `POST /networks/create` with `Driver`, `IPAM.Config`, `Options`, `Labels`, `Internal`, `Attachable`, and `EnableIPv6`. Never pre-create compose networks: compose rejects a network that exists without its `com.docker.compose.network` labels. On a subnet conflict, drop `IPAM.Config` and warn.

### 5.5 Containers (opt-in)
See section 8.

### 5.6 Finish
1. The run summary lists migrated, skipped, and failed items with their reasons.
2. Compose projects are listed from the `com.docker.compose.project`, `.project.working_dir` and `.project.config_files` labels, with the command `docker compose -p <p> -f <files> up -d` (or a button that runs it). The working dir can be a Windows path or a `\\wsl$` or `/mnt/c` path.
3. Settings: `settings.json`/`settings-store.json` and `daemon.json` are only **read**, while DD may still run. A file DD is rewriting at that moment fails to parse and stops the plan with the path, rather than migrating half a file. Only Wisp's `config.toml` is written. The `credsStore` and context switch in `config.json` (section 7) is not implemented; it must wait until DD has quit, which is why the notes tell the user what to change after uninstalling.
4. The notes end with the uninstall guidance: DD was only read; keep it until the containers run on Wisp; each start of DD resets `credsStore` and `currentContext`; uninstalling deletes `docker-desktop` and `docker-desktop-data` with every image, container and volume, migrated or not. Wisp never deletes DD data.
5. Credential notes per helper: `desktop` stores into Credential Manager, so Wisp's `wincred` most likely finds the logins, but `docker-credential-desktop` leaves with DD and the entry must become `wincred`; `wincred` keeps working; any other `credHelpers` entry (`ecr-login`, `gcloud`, ...) has its own source and only needs its binary on PATH after DD is gone.

### 5.7 Read-only guarantee for DD (GH-95)
What the migration sends to DD's engine: `GET` requests (info, version, lists, inspects, `/images/get`, `/containers/{id}/archive`), and for each volume one `POST /containers/create` and one `DELETE /containers/{id}?v=1&force=1` of its own never-started helper. No image, volume, tag or network is created, changed or removed there.
- Verified against fake engines (`crates/wisp-migrate/tests/read_only.rs`): the API's image, volume and container lists are byte-identical before and after, and the request log holds no other write.
- Verified with two `wisp-test-mig-*` engines (`crates/wisp-cli/tests/migrate_wsl.rs`): `docker image ls`, `volume ls` and `ps -a` are byte-identical before and after for a source without images (TC-3), a source whose only image declares a `VOLUME` (TC-1), and the full migration.
- Settings and the plan's JSON output show proxy and mirror URLs with the user info replaced (`http://user:***@proxy`).

## 6. Path B assessment (DD not running)

**Recommendation: later, in a restricted form. Never as a file-level merge.**

Why a direct merge into Wisp's data-root is **never** an option:
- An `overlay2` data-root is a set of tightly coupled indexes:
  - `image/overlay2/imagedb`, `layerdb/sha256/<chainID>/{cache-id,diff,parent,size}`, and `repositories.json`
  - `overlay2/<random cache-id>/{diff,link,lower}`, plus the short-link names in `overlay2/l/`, which must be unique
  - `volumes/metadata.db` (bbolt), which holds labels and options
  - `network/files/local-kv.db`, `buildkit/`, and `containers/`

  Merging two data-roots means rewriting these indexes while dockerd is stopped, with no upstream tool and silent corruption if it goes wrong.
- When DD uses the containerd image store (fresh installs ≥ 4.34, many installs after 4.100), images live in `/var/lib/containerd` (content store, snapshotter, `meta.db`). A graphdriver engine cannot read that at all.
- Where the data-root sits inside the disk differs by version (`/version-pack-data/community/docker`, `/data/docker`, `/mnt/docker-desktop-disk/data/docker`; all unverified).

Why it is risky even read-only:
- `wsl --mount --vhd <path> --bare` needs admin (UAC). WSL has no read-only VHD attach. Attaching the VHDX read-write updates its header and log (VHDX metadata), which breaks the "never modify DD data" rule.
  - Mitigation 1: attach a **differencing child** made with `diskpart create vdisk file=child.vhdx parent=<DD vhdx>`. The parent is opened read-only. That `wsl --mount` accepts differencing disks is **unverified**.
  - Mitigation 2: copy the whole VHDX first (28.6 GB on this machine).
- Even with `-o ro`, mounting ext4 replays a dirty journal. Use `ro,noload` and mount the child disk, never the original.
- If DD starts while the disk is attached, it fails or corrupts state. Wisp must hold a guard (check processes and pipes, and keep the user informed).
- Hyper-V and Docker VMM disks are whole partitioned disks, and `.raw` from 4.100 is another format. Each needs separate handling.

The restricted Path B worth building later is an "offline rescue": DD is broken or uninstalled, but the VHDX still exists.
1. Make a differencing child of DD's data disk. Attach it with `wsl --mount --vhd --bare` (admin) and mount it `ro,noload` in the `wisp` distro.
2. Start a **temporary second dockerd** in the `wisp` distro with:
   - `--data-root` pointing at a writable overlay or snapshot of the DD data-root
   - its own `-H unix:///run/wisp-migrate.sock`, `--exec-root` and `--pidfile`
   - `--containerd-namespace wisp-migrate` and `--containerd-plugins-namespace wisp-migrate-plugins`
   - `--iptables=false --ip6tables=false --bridge=none`

   Engine 29 opens a 24.x `overlay2` data-root, because in-place upgrades are supported. If DD used the containerd store, also start a temporary containerd on the snapshot's `/var/lib/containerd`.
3. Run the **unchanged Path A pipeline** against that socket, through the agent (#23).
4. Tear down: stop dockerd, unmount, detach, and delete the child disk.

That reuses all of Path A's logic and is safe for DD's file. It needs admin, the agent's help, and real testing across 3–4 layouts, which is why it is "later" and not MVP.

## 7. Settings migration mapping

### `daemon.json` (`%USERPROFILE%\.docker\daemon.json`) → Wisp `docker.daemon` config (#31)

| Key | Action |
|---|---|
| `registry-mirrors`, `insecure-registries`, `allow-nondistributable-artifacts` | Copy. |
| `builder` (`gc.enabled`, `gc.defaultKeepStorage`, policies) | Copy. The owner has `20GB` / enabled. |
| `features` | Copy, except `containerd-snapshotter`, which Wisp owns (ADR-010). |
| `experimental`, `debug` | Copy if `true`. `false` is the default, so drop it. |
| `dns`, `dns-search`, `dns-opts`, `default-address-pools`, `bip`, `fixed-cidr-v6`, `ipv6`, `mtu` | Copy, and warn about subnet conflicts with WSL and Wisp networks. |
| `log-driver`, `log-opts`, `log-level` | Copy only if the user set them (DD's default is `json-file`). Otherwise keep Wisp's `local` default. |
| `default-ulimits`, `default-shm-size`, `max-concurrent-downloads`/`uploads`, `shutdown-timeout`, `live-restore` | Copy. |
| `proxies` | Copy. |
| `hosts`, `data-root`, `exec-opts`, `cgroup-parent`, `storage-driver`, `runtimes`, `default-runtime`, `tls*`, `group` | Drop with a note (protected or meaningless in Wisp). |
| `%ProgramData%\Docker\config\daemon.json` | Ignore. It is for the Windows-containers engine (#69). |

### DD settings (`settings.json` / `settings-store.json`) → Wisp

| DD key (camelCase / PascalCase) | Action |
|---|---|
| `overrideProxyHttp`, `overrideProxyHttps`, `overrideProxyExclude` when `proxyHttpMode=manual` | Map to `daemon.proxies` and `config.json` `proxies.default`. `system` needs nothing. |
| `memoryMiB`, `cpus`, `swapMiB` | Hyper-V only (WSL ignores them). Offer them as suggestions for the Wisp caps (#38). Do not apply them silently. |
| `diskSizeMiB` | Information only. |
| `useContainerdSnapshotter` | Detection input (image ID semantics, hidden-store warning). Not migrated. |
| `autoStart` | Suggest as a Wisp autostart default (#59). |
| `kubernetesEnabled` | Note that Wisp has no Kubernetes in the MVP (#68). |
| `exposeDockerAPIOnTCP2375` | Warn: not supported (ADR-006). |
| `integratedWslDistros`, `enableIntegrationWithDefaultWslDistro` | Information only (a possible future feature). |
| `dataFolder`, `customWslDistroDir`, `wslEngineEnabled`, `useWindowsContainers` | Detection only. |

### `~/.docker/config.json` (back it up first to `config.json.wisp-backup-<timestamp>`)

| Field | Action |
|---|---|
| `credsStore: "desktop"` | Before switching, run `docker-credential-desktop.exe list`; it works with DD stopped, as tested. Set `credsStore` to `wincred`. Run `docker-credential-wincred.exe list` and compare the server URLs. Forum reports say the desktop helper wraps wincred on Windows, so logins likely survive. List any registry that disappeared and ask the user to `docker login` again. On the owner's machine both lists are empty. |
| `credHelpers` entries set to `desktop` | Also change them to `wincred`. |
| `auths` | Keep it. Never print it. |
| `currentContext` | Set to `wisp`. DD may reset it on its next start (#12), and `wisp doctor` checks. |
| `cliPluginsExtraDirs` | Remove entries under DD's install dir, because Wisp's CLI bundle (#29) provides compose and buildx. Keep the others. |
| `plugins`, `proxies`, `detachKeys`, `psFormat`, `features`, `aliases` | Keep. |

The `wincred` helper must be on PATH after DD is uninstalled. Wisp ships `docker-credential-wincred.exe` in its CLI bundle (#29).

### Contexts
Create `wisp` (`npipe:////./pipe/wisp_engine`, per ADR-006). **Do not delete or edit `desktop-linux` or `default`.** DD owns them, and they keep working if DD stays installed. The buildx `current` file points to the `docker_engine` default builder, and it follows the context once `wisp` is current.

## 8. Container recreation

**Recommendation: MVP opt-in (default off), standalone containers only, created but not started.** Starting them is a second explicit step after DD has quit. Skip containers that:
- carry compose labels (list them as projects instead)
- are DD extensions or Kubernetes
- have `AutoRemove=true`
- use `NetworkMode: container:<id>` or `PidMode`/`IpcMode` `container:` pointing at a container that is not selected

Build the create body from `GET /containers/{id}/json`, **diffed against `GET /images/{Config.Image}/json` `.Config`**, so the image's defaults are not frozen into the container.

| Carry over | From |
|---|---|
| `Image` | `Config.Image` (the name). If that is an ID, use the migrated image ID. |
| `Cmd`, `Entrypoint` | Only if they differ from the image's. |
| `Env` | Only entries that are missing from or differ in the image env. |
| `Labels` | Only labels that are not in the image's labels. |
| `WorkingDir`, `User`, `StopSignal`, `StopTimeout`, `Healthcheck`, `Shell` | Only if they differ from the image. |
| `ExposedPorts`, `Volumes` | Only those not in the image. |
| `Tty`, `OpenStdin`, `StdinOnce`, `AttachStdin`/`out`/`err` | As they are. |
| `Hostname`, `Domainname` | Only if `Hostname` is not the 12-character ID prefix. |
| `HostConfig` | `Binds`, `Mounts`, `PortBindings`, `PublishAllPorts`, `RestartPolicy`, `NetworkMode`, `CapAdd`/`CapDrop`, `Privileged`, `Devices`, `DeviceRequests` (GPU; warn), `ExtraHosts`, `Dns*`, `Tmpfs`, `ShmSize`, `Sysctls`, `Ulimits`, `Memory`/`MemorySwap`/`NanoCpus`/`CpuShares`/`CpusetCpus`/`PidsLimit`, `SecurityOpt`, `Init`, `ReadonlyRootfs`, `GroupAdd`, `VolumesFrom`, `Links`, `OomScoreAdj`, `UsernsMode` |
| `HostConfig.LogConfig` | Only if it is not DD's default `json-file` without options. |
| `NetworkingConfig.EndpointsConfig` | For each network: `Aliases` (minus the auto-added short ID and container name), `IPAMConfig` (static IPs), `Links`, `DriverOpts`, `MacAddress`. |
| Name | The same name. On conflict, append `-dd`. |

Never carry `Id`, `Created`, `State`, `Path`/`Args` (derived), `ResolvConfPath`, `HostsPath`, `HostnamePath`, `LogPath`, `Driver`, `GraphDriver`, inspect-form `Mounts`, `NetworkSettings` (except the endpoint fields above), `HostConfig.ContainerIDFile`, `ConsoleSize`, `Runtime` other than `runc`, `Isolation`, or `Platform`.

Pitfalls:
- **Bind sources:**
  - Inspect `Mounts[].Source` shows DD-internal paths (`/run/desktop/mnt/host/c/...`, `/host_mnt/c/...`), and `Binds` keeps the client's original string, for example `C:\src:/app`.
  - Prefer `Binds` and translate DD paths back to Windows form. Wisp's relay (#27) translates them again.
  - `\\wsl$\<distro>` sources only work while that distro exists.
- `/var/run/docker.sock` binds work as they are, because the `wisp` distro has its own socket.
- `host.docker.internal` is handled by #28. Remove any `ExtraHosts` entry that DD added.
- The container's **writable layer is lost**. A later opt-in could use `GET /containers/{id}/export` (which does not modify DD) and `POST /images/create?fromSrc=-` on Wisp, then recreate from that image with the original config. `POST /commit` would add an image to DD, so do not use it.
- Port conflicts and duplicate work if DD is still running. Start the containers only after DD has quit.
- `RestartPolicy=always`/`unless-stopped` containers start on the next Wisp engine start. Restore the restart policy only after the user's first explicit start, or warn about it.

## 9. Test plan for #57

Run it on the owner's machine (DD 4.26.1, dual distro, overlay2). It is the first time DD runs during this work.

**T0 Baseline (DD stopped).** Record:
- size, mtime and sha256 of `wsl\data\ext4.vhdx`, plus `settings.json`, `config.json` and `daemon.json`
- `wsl -l -v`
- the `Lxss` keys

**T1 Detection (DD stopped).** `wisp migrate detect --json` reports:
- version 4.26.1 and the WSL backend
- layout DualDistro, data disk `...\wsl\data\ext4.vhdx` at 28.6 GB (upper bound)
- `running=false`, `containerdStore=false`, credsStore `desktop`
- a warning that `docker-desktop-data` is the default distro

Unit tests cover the same function with fixture trees:
- mono-distro `disk\docker_data.vhdx`
- a custom `CustomWslDistroDir`
- `settings-store.json` with PascalCase keys and a UTF-8 BOM
- Hyper-V `DockerDesktop.vhdx`
- no HKLM `1.0` key (≥ 4.48)
- an HKCU-only per-user install
- a `\\?\` `BasePath`

**T2 Start DD.** Start it manually, **without updating**. Snapshot the source:
- `docker -c desktop-linux image ls --digests --no-trunc`, `volume ls`, `ps -a`, `network ls`, `system df -v`
- a per-volume checksum manifest (the Rust manifest code, or a throwaway `alpine` container with `find | sha256sum`)

**T3 Fixtures.** On DD, add (this changes DD's data; it is test data the owner agrees to):
- volume `wisp-test-vol` with mixed owners (`chown 999:999`), modes `0700`/`4755`, a symlink, a hardlink, a 1 GB file and 10k small files, and the labels `a=b` and `com.docker.compose.project=demo`
- a `local` volume with `o=bind`, `device=/run/desktop/mnt/host/c/tmp/x`
- standalone container `wisp-test-ctr` (`-p 18080:80 -e FOO=bar -v wisp-test-vol:/data --restart unless-stopped nginx:alpine`)
- a small compose project

**T4 Images.**
- Migrate all tagged images. Measure MB/s and the total time, and record them in this document (the #55 speed question).
- Check:
  - every source ID exists in Wisp with the same `RepoTags`
  - `docker -c wisp run --rm <image> true` works for the selected image
  - re-running loads 0 bytes

**T5 Volumes.**
- Migrate them. The manifests of DD and Wisp must be identical (paths, sizes, modes, uid/gid, sha256).
- Labels and options must be equal (`docker volume inspect` diff).
- The bind-type volume has a translated `device` and no copied data.
- Confirm that the archive API includes volume content for a never-started container on both engines (the unverified assumption in 5.3).

**T6 Interrupt and resume.**
- Kill `wisp migrate` while a large volume and an image batch are in flight, then re-run.
- No duplicates. The half-copied volume is redone (it had `createdByMigration=true`). No helper containers are left on either engine (`label=dev.wisp.migration`).

**T7 Containers (opt-in).** `wisp-test-ctr` is created on Wisp and not started. After DD has quit, `docker start` serves on `:18080`, with `FOO=bar` and the volume data present. Its env has no image-default values duplicated into it. The compose project is listed with its working dir, and `docker compose up -d` reuses the migrated `demo` volume without a "not created by compose" warning.

**T8 Settings.** After DD has quit:
- `config.json.wisp-backup-*` exists, `credsStore` is `wincred`, and `currentContext` is `wisp`
- `desktop-linux` is unchanged
- `builder.gc` has moved into Wisp's daemon config, and `docker info` shows it
- Start DD again: record what it rewrites (expect `credsStore` and `currentContext`), and check that `wisp doctor` flags it (#12)

**T9 DD integrity.** Restart DD after the migration. Its image, volume and container lists (`docker image ls`, `volume ls`, `ps -a` in formats without relative times, byte-identical, as `migrate_wsl.rs` compares them) and the volume manifests equal the T2/T3 snapshot, apart from the T3 fixtures and any containers the user agreed to stop. VHDX size and mtime are *expected* to change because DD ran. That is why the #57 criterion should be reworded.

**T10 Negative cases.**
- DD in Windows-containers mode: the `/info` `OSType` check refuses.
- `docker_engine` served by Wisp itself: not detected as DD.
- Target volume name already exists, also when it appears between plan and run: skipped without `--overwrite`, its contents unchanged.
- A tag Wisp gives to another image: skipped without `--overwrite`.
- Two `wisp migrate` at once: the second refuses because of the lock.
- Disk space too low: refused before any write.
- DD quits mid-run: clean failure, and the run is resumable.

**Later (Path B), when built.** The same manifests from a differencing child disk. The parent VHDX keeps the same sha256 and mtime before and after (here that criterion does apply).

## Sources

- Docker Desktop release notes: https://docs.docker.com/desktop/release-notes/
- Back up and restore Docker Desktop data (disk paths for WSL, Hyper-V and VMM): https://docs.docker.com/desktop/backup-and-restore/
- Settings Management / `settings-store.json` location: https://docs.docker.com/enterprise/security/hardened-desktop/settings-management/configure-json-file/
- Docker Engine v29 (containerd image store default for fresh installs, graph drivers deprecated): https://www.docker.com/blog/docker-engine-version-29/ and https://docs.docker.com/engine/storage/containerd/
- Forum reports on `disk\docker_data.vhdx`, `main\ext4.vhdx` and moved disks: https://forums.docker.com/t/troubles-with-moving-docker-desktop-data-to-new-disk-in-version-4-46/149875 and https://forums.docker.com/t/docker-fails-to-change-the-disk-image-location/151938
- Forum reports on the data-root paths `version-pack-data` and `docker-desktop-disk`: https://forums.docker.com/t/path-changes-in-docker-desktop-for-windows/148702 and https://forums.docker.com/t/docker-image-path-under-wsl2/95323
- The desktop credential helper vs wincred: https://forums.docker.com/t/docker-windows-desktop-credentials-location/107251
- OrbStack migration (`orb docker migrate`, copies "containers, volumes, images", keeps DD data): https://docs.orbstack.dev/install
- Podman Desktop (manual save/load and a volume helper container): https://podman-desktop.io/docs/migrating-from-docker ; Rancher Desktop (save/load between its stores): https://docs.rancherdesktop.io/how-to-guides/migrating-images/

How other tools do it: OrbStack is the only one with a built-in one-click DD migration (images, volumes, containers, as a copy). Its internals are not documented, and it reportedly talks to DD's running engine **(unverified)**. Podman Desktop and Rancher Desktop only document manual `docker save`/`load` and helper-container volume tars. None of them reads DD's disk offline, which supports this document's Path A first, Path B later decision.

Note for ADR-010 (#19): upstream Engine 29 defaults fresh installs to the containerd image store and has deprecated graph drivers for future removal. Wisp's choice to keep `features.containerd-snapshotter` off must be set explicitly in the generated `daemon.json`, and it should be revisited. It also determines which skip rule in 5.2 applies.
