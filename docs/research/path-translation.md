# Windows host path translation for the Engine API

Research for #18. Feeds #27 (`translate_host_path`, `RequestRewriter`). Related: #20.

Raw data: [`path-translation-captures.json`](path-translation-captures.json) (171 cases). Each table row below cites its capture by `id`.

## TL;DR

- The Windows `docker` CLI and `docker compose` send host paths almost verbatim. They do not normalize separators, drive-letter case, UNC prefixes, or MSYS forms. The proxy sees whatever the shell produced.
- Host paths appear in exactly four request fields that Wisp must rewrite:
  1. `HostConfig.Binds[]` (the source part)
  2. `HostConfig.Mounts[].Source` with `Type=bind`
  3. the `device` option of a `local` volume with `o=bind`, sent either on `POST /volumes/create` or inline as `Mounts[].VolumeOptions.DriverConfig.Options`
  4. swarm service mounts, if Wisp ever supports swarm
- Everything else is client-side or a container path. That includes `docker cp`, `docker build`, `--security-opt seccomp=<file>`, `--env-file` and `--cidfile`.
- Six source forms translate to `/mnt/<lowercase drive>/<rest>`:
  - `C:\x`
  - `c:/x`
  - `/c/x` (Git Bash with `MSYS_NO_PATHCONV`, or `COMPOSE_CONVERT_WINDOWS_PATHS=1`)
  - `//c/x`
  - `\\?\C:\x`
  - `/run/desktop/mnt/host/c/x` (a Docker Desktop alias)
- Linux paths pass through unchanged. `//var/run/docker.sock` (sent by Testcontainers and by Git Bash users) collapses to `/var/run/docker.sock`.
- Git Bash without `MSYS_NO_PATHCONV` breaks most `-v` arguments before Docker sees them. A spec such as `-v $(pwd):/app` arrives as `G:\…\proj;C:\Program Files\Git\app`. This cannot be repaired safely, so reject it with an MSYS hint.
- Two kinds of relative path still reach the daemon, and the daemon cannot resolve either:
  - from CLI 24.0.7: `-v ./src:/app` and `-v ..\x:/app`
  - from `docker compose run -v`: `.:/x` and `./src:/x`
  
  Reject them with an explicit message.
- `\\wsl.localhost\<distro>\…` and `\\wsl$\…` reach the proxy unchanged.
  - If the path names the `wisp` distro, map it to a Linux path.
  - Other distros need a cross-distro bind mount through `/mnt/wsl`, which is the Docker Desktop mechanism. That is out of scope for M1, so reject with a clear error.
  - Network shares (`\\server\share`) get rejected.

## 1. Method

### Capture harness

The harness is in `.cache/research-paths/` and is not committed.

- `server.mjs` is a fake Engine API server written in Node 24. It listens on `\\.\pipe\wisp_research_capture` and advertises API 1.43 with `OSType: linux`. It answers the endpoints the CLI and compose call:
  - `/_ping`, `/version`, `/info`
  - image inspect
  - container create, inspect, list, start and wait
  - network list, create and inspect
  - volume get and create
  - archive `HEAD`, `PUT` and `GET`
  - `/build`
  
  It keeps enough state for `docker compose up -d` to finish, and it logs every request: method, URL, query, the exact UTF-8 body for JSON, and entry names for tar bodies.
- `run.mjs` runs each case in the real shell and records stdout, stderr, the exit code and the requests the case caused:
  - `powershell.exe` 5.1 and `pwsh.exe` 7: `-EncodedCommand`
  - `cmd.exe`: a UTF-8 `.cmd` file with `chcp 65001`
  - Git for Windows `bash.exe` (MSYS2): a `.sh` script
- Environment: `DOCKER_HOST=npipe:////./pipe/wisp_research_capture`, plus an empty `DOCKER_CONFIG` so the Docker Desktop credential helper is never touched. PowerShell and cmd cases run without `PWD`, `HOME` or `OLDPWD`, as a real Windows session would. A first run inherited a stale `PWD` from the launcher; those results were discarded.
- Working directories:
  - `G:\dev\workspaces\arellak\Wisp\.cache\research-paths\proj`, on a non-`C:` drive on purpose
  - `…\Proj Ü space`, which has a space and a non-ASCII character

### Clients

- `docker` 24.0.7 (build afdd53b) and `docker compose` v2.23.3-desktop.2. Both are the binaries shipped in the installed Docker Desktop.
- Docker Desktop itself was not started.
- Newer CLIs could not be captured because downloading them was not permitted in this session. Differences in the current `docker/cli` master were read from source and are noted inline; see §3.4.

### Web research

Docker docs, `docker/cli`, `compose-spec/compose-go` and `docker/for-win` issues, the Docker forums, and Microsoft's WSL docs. See §11 for sources.

### What was not tested

- No WSL distro was entered. The only non-Docker-Desktop distro present, `wisp-test-memory`, belongs to another test run.
- Cross-distro behaviour (§8) is therefore based on research, not measurement.
- Docker Desktop's own translation (§7) was not observed live.

## 2. API fields that carry host paths

### Must translate (request side)

| # | Endpoint | Field | Condition | Captures |
|---|---|---|---|---|
| F1 | `POST /containers/create` (all `/vX.Y` prefixes and unversioned) | `HostConfig.Binds[]`: the part before the first non-drive `:` | the source is path-like, not a volume name (§4.2) | `ps.v.*`, `cmd.v.*`, `bash.v.*`, `*.compose.short` |
| F2 | `POST /containers/create` | `HostConfig.Mounts[].Source` | `Type == "bind"` | `ps.mount.bind-*`, `ps.compose.long`, `ps.compose.secrets` |
| F3 | `POST /containers/create` | `HostConfig.Mounts[].VolumeOptions.DriverConfig.Options.device` | `Type == "volume"`, `DriverConfig.Name` is `""` or `local`, and the `o` list contains `bind` or `rbind` | `ps.mount.volume-opt-device` |
| F4 | `POST /volumes/create` | `DriverOpts.device` | `Driver` is `""`, absent, or `local`, and the `o` list contains `bind` or `rbind` | `ps.volume.create-*`, `ps.compose.volopts`, `bash.volume.create-bind` |
| F5 | `POST /services/create`, `POST /services/{id}/update` | `TaskTemplate.ContainerSpec.Mounts[]`, same rules as F2 and F3 | only if swarm is ever supported | not captured |

### Do not translate

These either never carry a Windows host path or are handled by the client.

| Field / feature | What is sent | Capture | Action |
|---|---|---|---|
| `docker cp` (`HEAD`/`PUT`/`GET /containers/{id}/archive?path=`) | `path` is the **container** path. The host file travels as a tar body, and the host path never leaves the client. | `ps.cp.*`, `bash.cp.to-container` | none |
| `docker build` (classic builder, `POST /build`) | The context is a tar body. `dockerfile=` is relative to the context, even with `-f C:\abs\Dockerfile`. Compose sends a compressed tar. | `ps.build.*`, `ps.compose.build-legacy` | none. BuildKit streams the context over its session, so no host path is involved there either. |
| `--security-opt seccomp=C:\…\profile.json` | The CLI reads the file and sends `seccomp={…json…}`. | `ps.opt.security-seccomp-file` | none |
| `--env-file`, `--label-file` | read by the client | `ps.opt.env-file` | none |
| `--cidfile C:\…\cid.txt` | `HostConfig.ContainerIDFile` holds the Windows path verbatim. The CLI writes the file; dockerd ignores the field. | `ps.opt.cidfile` | leave untouched |
| `--device /dev/fuse` | `HostConfig.Devices[].PathOnHost`, a device path inside the distro | `ps.opt.device` | leave untouched |
| `Config.Volumes` keys, `Config.WorkingDir`, `Mounts[].Target`, the target part of `Binds` | container paths | `ps.v.anonymous`, `ps.opt.workdir-windows` | never translate. Optionally detect MSYS damage for a better error (§6). |
| `Mounts[].Source` with `Type=volume` | a volume name | `ps.mount.volume-plain` | none |
| `Mounts[].Type=tmpfs` | no source | `ps.mount.tmpfs` | none |
| `cifs` or `nfs` volume `device` (`//fileserver/share`, `:/export`) | a remote device, not a host path | `ps.volume.create-cifs`, `ps.volume.create-nfs` | none, because the `o` list has no `bind` |
| `HostConfig.VolumesFrom` | container names | none | none |

### Response side (reverse mapping, §9)

| Endpoint | Fields |
|---|---|
| `GET /containers/{id}/json` | `HostConfig.Binds[]`, `HostConfig.Mounts[].Source`, `Mounts[].Source` |
| `GET /containers/json` | `Mounts[].Source` |
| `GET /volumes`, `GET /volumes/{name}` | `Options.device` (and `Mountpoint`, which is a daemon path) |
| `GET /system/df` | volume `Mountpoint` and `Options` |
| error bodies (`{"message": …}`) | for example `bind source path does not exist: /mnt/c/src` |

## 3. What the clients actually send

### 3.1 docker CLI (Windows build 24.0.7)

- `-v` / `--volume`:
  - Split into Binds by `ParseVolume`. The source is sent **byte-identical** to the argument: separators, drive-letter case and a trailing `\` are all kept.
  - Only `.` and `.\…` are made absolute with `filepath.Abs`, and the result uses backslashes. `./src`, `../x` and `..\x` are sent **relative**.
  - This is a bug in 24.x: the check uses `"." + filepath.Separator`. The current `docker/cli` master resolves any `.`-prefixed non-absolute source. Old CLIs stay in the wild, so Wisp must still reject relative sources.
- `--mount`:
  - The source is sent verbatim in `Mounts[].Source`.
  - Same relative behaviour as `-v`: `.` and `.\src` become absolute and `./src` stays relative. Current master resolves any `.`-prefixed value.
  - Newer CLIs also send `BindOptions.CreateMountpoint` (`bind-create-src`) and the recursive read-only options. Neither changes the source.
- Validation the CLI does itself (`ps.v.too-many-colons`, `ps.v.empty-*`, `ps.mount.bind-*`):
  - `-v C:\src:/app:ro:extra` → `invalid spec: …: too many colons`
  - `-v :/app` and `-v C:\src:` → `invalid spec: …: empty section between colons`
  - `--mount` without a target → `target is required`
  - `--mount` with an unknown key → `unexpected key 'foo'`
  - `--mount type=bind` with `volume-opt` → `cannot mix 'volume-*' options with mount type 'bind'`
  - CSV quoting errors
- The CLI does **not** validate the following; they reach the daemon unchanged:
  - mode flags (`:bogus`, `:cached`, `:nocopy` on a bind)
  - Windows or relative targets (`C:\src:C:\app`, `C:\src:app`)
  - UNC paths, named pipes (`-v \\.\pipe\…`, `--mount type=npipe`), and paths that do not exist
- A one-part spec is an anonymous volume. `-v C:\src` becomes `Config.Volumes {"C:\\src":{}}`, a Windows path used as a container path, which dockerd rejects.
- JSON encoding: non-ASCII is sent as raw UTF-8. Go's encoder escapes `<`, `>` and `&` as `\u003c` and so on. Backslashes are JSON-escaped, so `C:\src` is the bytes `"C:\\src"`.

### 3.2 Shells

**PowerShell**

- `${PWD}` expands to `G:\…\proj`: backslashes, uppercase drive, and spaces kept inside a single argument even without quotes (`ps.v.pwd-space-unquoted`).
- Windows PowerShell 5.1 does **not** expand `~`, so `~/src:/app` is sent as-is.
- `pwsh` 7 expands `~` to `C:\Users\<user>/src`, with mixed separators (`pwsh.v.tilde`).

**cmd**

- `%cd%` expands to `G:\…\proj`.
- Quoting either the whole spec or only `%cd%` gives the same bytes (`cmd.v.cd-space-*`).

**Git Bash (MSYS2), default settings**

An argument that looks like a POSIX path list is rewritten before `docker.exe` sees it:

- `/x` becomes `C:\Program Files\Git\x`.
- `:` becomes `;`.

Results:

| Argument | Sent |
|---|---|
| `-v /c/src:/app` | `C:\src;C:\Program Files\Git\app` |
| `-v $(pwd):/app` | `G:\…\proj;C:\Program Files\Git\app` |
| `-v .:/app` | `.;C:\Program Files\Git\app` |
| `-v ./src:/app` | `G:\…\proj\src;C:\Program Files\Git\app` (MSYS made it absolute) |
| `-v /var/run/docker.sock:/var/run/docker.sock` | `C:\Program Files\Git\var\run\docker.sock;C:\Program Files\Git\var\run\docker.sock` |

Exceptions and related forms:

- Arguments starting with `//` are passed through with the `//` intact: `//c/src:/app`, `//var/run/docker.sock:/var/run/docker.sock`, `//wsl.localhost/…`.
- `-v "$(pwd -W)":/app` sends `G:/…/proj:/app`.
- `-v 'C:\src:/app'` (quoted Windows form) is sent verbatim.
- `--mount type=bind,source=$(pwd)` sends `G:/…/proj`, a forward-slash Windows path, because MSYS converts `key=/path`.
- `--mount source=/var/run/docker.sock` sends `C:/Program Files/Git/var/run/docker.sock`. This is wrong, but it still looks like a valid Windows path.
- Container-side arguments are damaged too:
  - `-w /app` → `WorkingDir: "C:/Program Files/Git/app"`
  - `-v /data` → `Config.Volumes {"C:/Program Files/Git/data":{}}`

**Git Bash with `MSYS_NO_PATHCONV=1`** (or `MSYS2_ARG_CONV_EXCL='*'`)

- Raw POSIX forms are sent: `/c/src:/app`, `/g/dev/…/proj:/app`, `/c/Users/<user>/src:/app` (from `~`), `/var/run/docker.sock:…`.
- `.` is made absolute by the CLI with backslashes (`bash.noconv.v.dot`).

### 3.3 docker compose (v2.23.3)

**Short syntax** (`./src:/app`)

- Resolved against the project directory with Windows `filepath.Join`, giving `G:\…\proj\src` with backslashes.
- `~/cfg` becomes `C:\Users\<user>\cfg`.
- Absolute Windows paths keep their original separators (`c:/abs/fwd` stays as is).
- UNC paths pass through.
- Compose **always appends a mode**: `:rw`, `:ro`, or `:rw,z`.
- Binds go to `HostConfig.Binds` (because `create_host_path` defaults to `true`). Named volumes go to `Mounts` with `Type=volume` and a project-prefixed name.

**Long syntax**

- `type: bind` goes to `Mounts[]`, with an absolute backslash `Source` and `ReadOnly` and `BindOptions.Propagation` set.
- Exception: `bind.create_host_path: true` goes to `Binds` (`…:rw`).
- `bind.selinux: Z` is **silently dropped** when the mount goes to `Mounts`. That is a compose limitation, not a Wisp concern.

**Secrets and configs** with `file: ./secret.txt`

- Become `Mounts[]` `Type=bind` with `ReadOnly=true`, an absolute Windows `Source`, and target `/run/secrets/<name>` or `/<config>`.
- These must be translated too (`ps.compose.secrets`).

**Top-level `volumes:` with `driver_opts`** (`type: none`, `o: bind`, `device: ./data`)

- Compose resolves a relative `device` to `G:\…\proj\data`.
- An absolute `C:\abs\data` passes through.
- If `driver:` is omitted, the request has **no** `Driver` field at all.
- `cifs` with `device: //fileserver/share` passes through untouched.
- Containers then reference these volumes by name in `Binds` (`volopts_relbind:/rel:rw`).

**`${PWD}`**

- Not set in PowerShell or cmd. Compose warns and fails client-side with `invalid spec: :/pwd: empty section between colons`.
- If the user sets `$env:PWD`, the backslash path is sent.
- Git Bash exports `PWD` as `G:/…/proj` (forward slashes), or as `/g/…/proj` with `MSYS_NO_PATHCONV=1`.

**`COMPOSE_CONVERT_WINDOWS_PATHS=1`**

- Service volume sources become `/c/abs/win` and `/g/dev/…`: lowercase drive and forward slashes. compose-go's comment says "Volume path are expected to be linux style /c/my/path/shiny/".
- Not applied to `driver_opts.device`, secrets, configs, or UNC paths.

**Other**

- `docker compose run -v .:/extra -v ./src:/extra2` sends `.:/extra:rw` and `./src:/extra2:rw` **unresolved** (`ps.compose.run-v`).
- `--project-directory` with spaces and non-ASCII characters works: you get an absolute backslash path.
- `docker compose config` shows the same normalized sources (`ps.compose.short-config`).

### 3.4 Differences expected in newer clients (not captured)

- **docker CLI 25+ and master**: `-v` and `--mount` sources starting with `.` are absolute-ized client-side. Expect fewer relative paths, never more. Everything else in §3.1 is unchanged in `opts.go` and `opts/mount.go`.
- **docker compose newer than v2.23.3**: the conversion logic in compose-go is unchanged. Whether `compose run -v` relative paths are resolved now was not checked, so keep the reject rule.

## 4. Translation rules (normative for #27)

Configuration inputs:

| Input | Default | Meaning |
|---|---|---|
| `ROOT` | `/mnt/` | the `[automount] root` of the `wisp` distro. Read it from the distro config; do not hardcode it. Docker Desktop also honours a custom `root`. |
| `SELF` | `wisp` | the Wisp distro name |

### 4.1 `translate_host_path(src) -> Result<String, PathError>`

Apply the first matching rule. "Sep" means `\` or `/`.

| Rule | Pattern | Output |
|---|---|---|
| R0 | empty | `Err(Empty)` |
| R1 | contains `;` immediately followed by `[A-Za-z]:` and a separator (a path list made by MSYS) | `Err(MsysMangled)` |
| R2 | starts with `\\?\` or `\\.\` (either separator) | Followed by `X:` + sep: strip the prefix and continue at R3. Followed by `UNC\`: treat as `\\` + rest (R5). Followed by `pipe\`: `Err(NamedPipe)`. Anything else: `Err(UncShare)`. |
| R3 | `^[A-Za-z]:` + sep (a drive-absolute path) | `ROOT + lowercase(letter) + normalize(rest)`. See the normalization note below. |
| R3a | `^[A-Za-z]:` with nothing after it, or followed by a non-separator (`C:`, `C:src`) | `Err(DriveRelative)` |
| R4 | after R3, the Windows path is a converted Linux path: anything under `C:\Program Files\Git\` or `C:\Program Files (x86)\Git\`, or the root of `C:\msys64\`, `C:\cygwin64\`, `C:\cygwin\` and anything below it except `home\` (case-insensitive). MSYS2 and Cygwin homes hold user projects, and `$(pwd -W)` produces `C:/msys64/home/<user>/…` | `Err(MsysRootPath)` |
| R5 | starts with two separators (`\\host\…`, `//host/…`, or mixed) | Split host and the rest; the first matching sub-rule below applies. |
| R5.1 | host is `wsl.localhost` or `wsl$` (case-insensitive) and the next segment is `SELF` (case-insensitive) | `/` + normalize(rest after the distro). Return `/` if nothing follows. |
| R5.2 | host is `wsl.localhost` or `wsl$`, any other distro | `Err(CrossDistro { distro, path })` in M1; see §8 for later. |
| R5.3 | host is `.` and the next segment is `pipe` | `Err(NamedPipe)` |
| R5.4 | the input uses forward slashes (`//`) and the host is a single ASCII letter | same as R3 with that letter (the `//c/src` MSYS escape) |
| R5.5 | the input uses forward slashes (`//`) and the host is a standard Linux top-level directory: `bin boot dev etc home lib lib64 media mnt opt proc root run sbin srv sys tmp usr var` | collapse the leading slashes to one, then continue at R6 (`//var/run/docker.sock` → `/var/run/docker.sock`) |
| R5.6 | anything else (`\\server\share`, `//server/share`, `\\c\src`) | `Err(UncShare)` |
| R6 | starts with a single `/` | Apply the first matching sub-rule below. |
| R6.1 | `/<letter>` or `/<letter>/…` (the first segment is exactly one ASCII letter; MSYS or compose-convert form) | `ROOT + lowercase(letter) + normalize(rest)` |
| R6.2 | `/run/desktop/mnt/host/<letter>/…` or `/host_mnt/<letter>/…` (Docker Desktop VM aliases) | `ROOT + letter + rest` |
| R6.3 | anything else (`/var/run/docker.sock`, `/home/…`, `/mnt/c/…`, `/mnt/wsl/…`) | **unchanged, byte-identical** |
| R7 | `~` or `~` + sep | `Err(Tilde)` |
| R8 | `.`, `..`, or starts with `./`, `.\`, `../`, `..\` | `Err(Relative)` |
| R9 | anything else (`src`, `foo/bar`) | `Err(Relative)`. Only reached for `Mounts` bind sources and volume `device`; in `Binds` this form is a volume name and never reaches the function (§4.2). |

**Normalization** for R3, R5.1 and R6.1:

- Split on both separators and drop empty and `.` segments.
- Resolve `..` lexically, **clamped at the drive or distro root**. `C:\..\..\etc` must become `/mnt/c/etc`, never `/etc`.
- Join with `/` and drop any trailing separator.
- The drive root maps to `ROOT + letter` with no trailing slash (`/mnt/c`).
- Keep the case of every segment except the drive letter. drvfs is case-preserving, and lookups are case-insensitive unless a directory has the per-directory case-sensitivity flag.
- Keep non-ASCII and spaces as they are. JSON is UTF-8, and drvfs maps UTF-16 names to UTF-8.

### 4.2 Binds entries: `translate_bind(spec)`

1. If the spec matches R1 (`;` + drive), return `Err(MsysMangled)` for the whole spec.
2. Find the end of the source. It is the first `:` that is not a drive colon. A drive colon is:
   - at index 1 after an ASCII letter, or
   - at index 5 after a `\\?\X` or `\\.\X` prefix (either separator).
   
   If there is no such `:`, return the spec unchanged; dockerd reports the error.
3. Classify the source:
   - It is a **volume name**, and the spec is returned unchanged, if it does not start with a separator, `.` or `~`, and is not drive-like (`X:`). Examples: `mydata`, `src`, `shortsyntax_named`.
   - Otherwise call `translate_host_path(source)`, then `out = translated + spec[idx..]`.
4. Leave the target and mode verbatim, including invalid ones such as `:bogus`, `C:\app` or `app`. dockerd validates them. Optionally map a target that matches R4 to `Err(MsysMangled)` for a better message.

### 4.3 Mounts entries

- `Type=bind` with a non-empty `Source`: `Source = translate_host_path(Source)?`. Keep every other field. A missing `Source` passes through; dockerd reports it.
- `Type=volume` with a `VolumeOptions.DriverConfig` whose `Name` is `""` or `local`, and whose `Options.o` split on `,` contains `bind` or `rbind`: translate `Options.device`.
- `Type=npipe`: `Err(NamedPipe)`.
- Other types (`tmpfs`, `image`, `cluster`, plain `volume`): untouched.

### 4.4 `POST /volumes/create`

Translate `DriverOpts.device` when all three hold:

- `Driver` is absent, `""` or `local`.
- `DriverOpts.o` split on `,` contains `bind` or `rbind`.
- `device` is present.

`type: none` is the usual value but is not required.

### 4.5 Rewriter mechanics

- Parse the body as a generic JSON value (`serde_json::Value`), change only these fields, and re-serialize. That preserves unknown and version-specific fields.
- Recompute `Content-Length` and accept chunked request bodies.
- `null` `Binds` and `Mounts` are common (`"Binds":null`); leave them `null`.
- Translation is **idempotent**: translating `/mnt/c/src` again yields `/mnt/c/src`. Recreate tools such as Watchtower or Portainer's duplicate action, which feed inspect output back into create, therefore work whether or not inspect output is reverse-mapped.

## 5. Mapping table (client form → bytes sent → Linux path)

Notation:

- `…\proj` is `G:\dev\workspaces\arellak\Wisp\.cache\research-paths\proj`. `/mnt/g/…/proj` is its translation.
- Field `B` is `HostConfig.Binds`, `M` is `HostConfig.Mounts[].Source`, `V` is `DriverOpts.device`, `Vol` is `Config.Volumes`, `WD` is `Config.WorkingDir`.
- Bytes are shown JSON-unescaped.

### 5.1 PowerShell (5.1; pwsh 7 where noted) and cmd: `docker` CLI

| Client form | Capture | Field: sent | Wisp result | Notes |
|---|---|---|---|---|
| `-v C:\src:/app` | `ps.v.backslash`, `cmd.v.backslash`, `ps.run.d` | B: `C:\src:/app` | `/mnt/c/src:/app` | `docker run` sends the same body as `docker create` |
| `--volume=C:\src:/app` | `ps.v.equals-form` | B: `C:\src:/app` | `/mnt/c/src:/app` | |
| `-v c:/src:/app` | `ps.v.forward-lower` | B: `c:/src:/app` | `/mnt/c/src:/app` | |
| `-v c:\src:/app` | `ps.v.lowercase-drive-backslash` | B: `c:\src:/app` | `/mnt/c/src:/app` | |
| `-v C:\Users\SomeOne\SRC:/app` | `ps.v.upper-mixed-case` | B: verbatim | `/mnt/c/Users/SomeOne/SRC:/app` | only the drive letter is lowercased |
| `-v C:\src\:/app` | `ps.v.trailing-backslash` | B: `C:\src\:/app` | `/mnt/c/src:/app` | trailing separator dropped |
| `-v C:/src\sub:/app` | `ps.v.mixed-separators` | B: verbatim | `/mnt/c/src/sub:/app` | |
| `-v D:\data:/data` | `ps.v.other-drive` | B: verbatim | `/mnt/d/data:/data` | |
| `-v Z:\share:/app` (mapped network drive) | `ps.v.mapped-network-drive` | B: verbatim | `/mnt/z/share:/app` | WSL does not automount network drives. Runtime check: `DriveNotMounted` (§6). |
| `-v C:\:/c` / `-v C:/:/c` | `ps.v.drive-root-*` | B: verbatim | `/mnt/c:/c` | |
| `-v C::/c` | `ps.v.drive-only` | B: `C::/c` | **error** `DriveRelative` | |
| `-v C:src:/app` | `ps.v.drive-relative` | B: `C:src:/app` | **error** `DriveRelative` | |
| `-v .:/app` | `ps.v.dot`, `cmd.v.dot` | B: `…\proj:/app` | `/mnt/g/…/proj:/app` | made absolute by the CLI |
| `-v .\src:/app` | `ps.v.dot-backslash-sub` | B: `…\proj\src:/app` | `/mnt/g/…/proj/src:/app` | made absolute by the CLI |
| `-v ./src:/app` | `ps.v.dot-slash-sub` | B: `./src:/app` | **error** `Relative` | CLI 24 bug; newer CLIs resolve it |
| `-v ..\proj:/app` / `-v ../proj:/app` | `ps.v.dotdot-*` | B: verbatim | **error** `Relative` | |
| `-v src:/app` | `ps.v.bare-relative` | B: `src:/app` | unchanged | the named volume `src`, per Docker semantics |
| `-v ~/src:/app` (5.1) | `ps.v.tilde` | B: `~/src:/app` | **error** `Tilde` | |
| `-v ~/src:/app` (pwsh 7) | `pwsh.v.tilde` | B: `C:\Users\<user>/src:/app` | `/mnt/c/Users/<user>/src:/app` | pwsh expands `~` itself |
| `-v ${PWD}:/app` | `ps.v.pwd`, `pwsh.v.pwd` | B: `…\proj:/app` | `/mnt/g/…/proj:/app` | |
| `-v "${PWD}\src:/app"` | `ps.v.pwd-sub` | B: `…\proj\src:/app` | `/mnt/g/…/proj/src:/app` | |
| `-v "$HOME\src:/app"` (pwsh) | `pwsh.v.home-sub` | B: `C:\Users\<user>\src:/app` | `/mnt/c/Users/<user>/src:/app` | |
| `-v ${PWD}:/app` in `Proj Ü space` (quoted or unquoted) | `ps.v.pwd-space-*` | B: `…\Proj Ü space:/app` | `/mnt/g/…/Proj Ü space:/app` | raw UTF-8, one argument |
| `-v .:/app` in `Proj Ü space` | `ps.v.dot-space-nonascii` | same | same | |
| `-v "C:\Users\Jürgen\Projekt ü 日本:/app"` | `ps.v.nonascii-literal` | B: verbatim | `/mnt/c/Users/Jürgen/Projekt ü 日本:/app` | |
| `-v %cd%:/app` | `cmd.v.cd` | B: `…\proj:/app` | `/mnt/g/…/proj:/app` | |
| `-v "%cd%:/app"` / `-v "%cd%":/app` in a directory with spaces | `cmd.v.cd-space-*` | B: `…\Proj Ü space:/app` | `/mnt/g/…/Proj Ü space:/app` | |
| `-v %USERPROFILE%\src:/app` | `cmd.v.userprofile` | B: `C:\Users\<user>\src:/app` | `/mnt/c/Users/<user>/src:/app` | |
| `-v C:\src:/app:ro` / `:rw` | `ps.v.ro`, `ps.v.rw` | B: `C:\src:/app:ro` | `/mnt/c/src:/app:ro` | mode kept verbatim |
| `-v C:\src:/app:z` / `:ro,Z` | `ps.v.z`, `ps.v.ro-Z` | B: verbatim | `/mnt/c/src:/app:ro,Z` | SELinux flags pass through; dockerd ignores them when SELinux is disabled |
| `-v C:\src:/app:rshared` | `ps.v.rshared` | B: verbatim | `/mnt/c/src:/app:rshared` | dockerd may reject it: `/mnt/c` is not a shared mount |
| `-v C:\src:/app:cached` / `:ro,delegated` | `ps.v.cached`, `ps.v.delegated-ro` | B: verbatim | translated, mode kept | macOS consistency flags are accepted and ignored by Linux dockerd |
| `-v C:\src:/app:nocopy` / `:bogus` | `ps.v.nocopy-on-bind`, `ps.v.bogus-mode` | B: verbatim | translated, mode kept | dockerd reports `invalid mode` |
| `-v C:\src:/app:ro:extra` | `ps.v.too-many-colons` | nothing sent | n/a | the CLI rejects it: `too many colons` |
| `-v :/app`, `-v C:\src:` | `ps.v.empty-*` | nothing sent | n/a | the CLI rejects it: `empty section between colons` |
| `-v C:\src` (no target) | `ps.v.source-only-drive` | Vol: `{"C:\\src":{}}` | unchanged | dockerd rejects the non-absolute container path; optional better error |
| `-v C:\src:C:\app` | `ps.v.windows-target` | B: verbatim | `/mnt/c/src:C:\app` | the target is untouched; dockerd rejects it |
| `-v C:\src:app` | `ps.v.relative-target` | B: verbatim | `/mnt/c/src:app` | dockerd rejects it |
| `-v \\wsl.localhost\Ubuntu\home\x:/app` | `ps.v.unc-wsl-localhost` | B: verbatim | **error** `CrossDistro` (M1) | §8 |
| `-v \\wsl$\Ubuntu\home\x:/app` | `ps.v.unc-wsl-dollar` | B: verbatim | **error** `CrossDistro` (M1) | |
| `-v //wsl.localhost/Ubuntu/home/x:/app` | `ps.v.wsl-localhost-forward` | B: verbatim | **error** `CrossDistro` (M1) | |
| `-v \\wsl.localhost\wisp\home\x:/app` | not captured (same bytes shape) | B: verbatim | `/home/x:/app` | the Wisp distro's own filesystem |
| `-v \\server\share\dir:/app` | `ps.v.unc-share` | B: verbatim | **error** `UncShare` | |
| `-v //server/share/dir:/app` | `ps.v.unc-forward` | B: verbatim | **error** `UncShare` | `server` is not a Linux top-level directory |
| `-v \\?\C:\src:/app`, `-v \\.\C:\src:/app` | `ps.v.unc-device-*` | B: verbatim | `/mnt/c/src:/app` | |
| `-v \\.\pipe\docker_engine:\\.\pipe\docker_engine` | `ps.v.npipe` | B: verbatim | **error** `NamedPipe` | |
| `-v //./pipe/docker_engine://./pipe/docker_engine` | `ps.v.npipe-forward` | B: verbatim | **error** `NamedPipe` | |
| `-v mydata:/data`, `-v mydata:/data:ro,nocopy` | `ps.v.named*` | B: verbatim | unchanged | |
| `-v /data` | `ps.v.anonymous` | Vol: `{"/data":{}}` | unchanged | |
| `-v /var/run/docker.sock:/var/run/docker.sock` | `ps.v.docker-sock` | B: verbatim | unchanged | the Wisp dockerd socket inside the distro |
| `-v //var/run/docker.sock:/var/run/docker.sock` | `ps.v.docker-sock-dbl` | B: verbatim | `/var/run/docker.sock:/var/run/docker.sock` | Testcontainers on Windows sends this form |
| `-v /home/user/src:/app`, `-v /mnt/c/src:/app` | `ps.v.linux-abs`, `ps.v.mnt-c` | B: verbatim | unchanged | |
| `-v /c/src:/app` | `ps.v.msys-style` | B: verbatim | `/mnt/c/src:/app` | R6.1 |
| `-v /run/desktop/mnt/host/c/src:/app` | `ps.v.desktop-style` | B: verbatim | `/mnt/c/src:/app` | Docker Desktop alias |
| several `-v` flags | `ps.v.multiple` | B: one entry each, in order | each translated on its own | |
| `--mount type=bind,source=C:\src,target=/app` | `ps.mount.bind-backslash` | M: `C:\src` | `/mnt/c/src` | |
| `--mount type=bind,src=c:/src,dst=/app,readonly` | `ps.mount.bind-forward-ro` | M: `c:/src`, `ReadOnly:true` | `/mnt/c/src` | |
| `--mount …,source=.` / `source=.\src` | `ps.mount.bind-dot*` | M: `…\proj`, `…\proj\src` | `/mnt/g/…/proj[/src]` | made absolute by the CLI |
| `--mount …,source=./src` | `ps.mount.bind-dot-sub` | M: `./src` | **error** `Relative` | |
| `--mount …,source=src` | `ps.mount.bind-bare-relative` | M: `src` | **error** `Relative` (R9) | |
| `--mount "type=bind,source=${PWD},…"` | `ps.mount.bind-pwd` | M: `…\proj` | `/mnt/g/…/proj` | |
| `--mount type=bind,source=%cd%,…` | `cmd.mount.bind-cd` | M: `…\proj` | `/mnt/g/…/proj` | |
| `--mount "type=bind,source=C:\My Dir ü,…"` | `ps.mount.bind-space-nonascii` | M: `C:\My Dir ü` | `/mnt/c/My Dir ü` | |
| `--mount …,bind-propagation=rslave,consistency=cached` | `ps.mount.bind-propagation-consistency` | M: `C:\src`, plus `BindOptions.Propagation`, `Consistency` | `/mnt/c/src`, other fields kept | |
| `--mount type=bind,source=\\wsl.localhost\Ubuntu\home\x,…` | `ps.mount.bind-unc` | M: verbatim | **error** `CrossDistro` | |
| `--mount type=bind,source=/var/run/docker.sock,…` | `ps.mount.bind-sock` | M: verbatim | unchanged | |
| `--mount type=bind,target=/app` (no source) | `ps.mount.bind-no-source` | M: no `Source` | unchanged | dockerd reports it |
| `--mount type=bind,source=C:\src,target=C:\app` | `ps.mount.bind-windows-target` | M: `C:\src`, Target `C:\app` | Source `/mnt/c/src` | dockerd rejects the target |
| `--mount "type=volume,…,volume-driver=local,volume-opt=type=none,volume-opt=o=bind,volume-opt=device=C:\data"` | `ps.mount.volume-opt-device` | `Mounts[].VolumeOptions.DriverConfig.Options.device`: `C:\data` | `/mnt/c/data` | F3 |
| `--mount type=volume,source=vol1,…` | `ps.mount.volume-plain` | M (volume): `vol1` | unchanged | |
| `--mount type=npipe,source=\\.\pipe\docker_engine,…` | `ps.mount.npipe` | `Type:npipe` | **error** `NamedPipe` | |
| `docker volume create --opt type=none --opt o=bind --opt device=C:\data` | `ps.volume.create-bind-backslash` | V: `C:\data` | `/mnt/c/data` | |
| same with `device=c:/data` | `ps.volume.create-bind-forward` | V: `c:/data` | `/mnt/c/data` | |
| same with `device=./data` | `ps.volume.create-bind-relative` | V: `./data` | **error** `Relative` | the CLI does not resolve it |
| `--opt type=cifs --opt device=//fileserver/share` | `ps.volume.create-cifs` | V: verbatim | unchanged | the `o` list has no `bind` |
| `--opt type=nfs --opt device=:/export` | `ps.volume.create-nfs` | V: verbatim | unchanged | |
| `docker cp C:\…\file.txt c1:/tmp/` | `ps.cp.to-container*` | `PUT …/archive?path=/tmp/` with a tar body | n/a | no host path is sent |
| `docker cp c1:/etc/hostname .\out.txt` | `ps.cp.from-container` | `GET …/archive?path=/etc/hostname` | n/a | |
| `docker build -f C:\…\Dockerfile C:\…\proj` | `ps.build.*` | `POST /build?dockerfile=Dockerfile`, tar body | n/a | |
| `--security-opt seccomp=C:\…\seccomp.json` | `ps.opt.security-seccomp-file` | `SecurityOpt: ["seccomp={json}"]` | n/a | inlined by the CLI |
| `--cidfile C:\…\cid.txt` | `ps.opt.cidfile` | `HostConfig.ContainerIDFile: "G:\…\cid.txt"` | unchanged | ignored by dockerd |
| `-w C:\app` | `ps.opt.workdir-windows` | WD: `C:\app` | unchanged | dockerd rejects it |

### 5.2 Git Bash: `docker` CLI

| Client form | Capture | Field: sent | Wisp result | Notes |
|---|---|---|---|---|
| `-v /c/src:/app` | `bash.v.c-src` | B: `C:\src;C:\Program Files\Git\app` | **error** `MsysMangled` | |
| `-v $(pwd):/app`, `"$(pwd)":/app`, `"$PWD:/app"` | `bash.v.pwd*`, `bash.v.PWD-var` | B: `…\proj;C:\Program Files\Git\app` | **error** `MsysMangled` | the most common Git Bash failure |
| same in `Proj Ü space` | `bash.v.pwd-space-nonascii` | B: `…\Proj Ü space;C:\Program Files\Git\app` | **error** `MsysMangled` | |
| `-v $(pwd):/app:ro` | `bash.v.ro` | B: `…\proj;C:\Program Files\Git\app;ro` | **error** `MsysMangled` | |
| `-v .:/app` | `bash.v.dot` | B: `.;C:\Program Files\Git\app` | **error** `MsysMangled` | |
| `-v ./src:/app` | `bash.v.dot-slash-sub` | B: `…\proj\src;C:\Program Files\Git\app` | **error** `MsysMangled` | |
| `-v ~/src:/app` | `bash.v.tilde` | B: `C:\Users\<user>\src;C:\Program Files\Git\app` | **error** `MsysMangled` | |
| `-v /home/user/src:/app` | `bash.v.linux-abs` | B: `C:\Program Files\Git\home\user\src;C:\Program Files\Git\app` | **error** `MsysMangled` | |
| `-v /var/run/docker.sock:/var/run/docker.sock` | `bash.v.docker-sock` | B: `C:\Program Files\Git\var\run\docker.sock;C:\Program Files\Git\var\run\docker.sock` | **error** `MsysMangled` | |
| `-v '\\wsl.localhost\Ubuntu\home\x:/app'` | `bash.v.unc-backslash` | B: `\\wsl.localhost\Ubuntu\home\x;C:\Program Files\Git\app` | **error** `MsysMangled` | |
| `-v //c/src:/app` | `bash.v.dbl-c-src`, `bash.noconv.v.dbl-c-src` | B: `//c/src:/app` | `/mnt/c/src:/app` | R5.4 |
| `-v //var/run/docker.sock:/var/run/docker.sock` | `bash.v.docker-sock-dbl` | B: verbatim | `/var/run/docker.sock:/var/run/docker.sock` | R5.5 |
| `-v //var/run/docker.sock://var/run/docker.sock` | `bash.v.docker-sock-dbl-both` | B: verbatim | `/var/run/docker.sock://var/run/docker.sock` | target left alone; dockerd cleans it |
| `-v //wsl.localhost/Ubuntu/home/x:/app`, `//wsl$/…` | `bash.v.unc-forward`, `bash.v.unc-wsl-dollar-forward` | B: verbatim | **error** `CrossDistro` (M1) | |
| `-v "$(pwd -W)":/app` | `bash.v.pwd-W`, `bash.noconv.v.pwd-W` | B: `G:/…/proj:/app` | `/mnt/g/…/proj:/app` | the recommended Git Bash form |
| `-v C:/src:/app` | `bash.v.drive-forward` | B: verbatim | `/mnt/c/src:/app` | |
| `-v 'C:\src:/app'` | `bash.v.drive-backslash-quoted` | B: verbatim | `/mnt/c/src:/app` | |
| `-v mydata:/data` | `bash.v.named` | B: verbatim | unchanged | |
| `-v /data` | `bash.v.anonymous` | Vol: `{"C:/Program Files/Git/data":{}}` | unchanged | dockerd rejects it. Optional MSYS hint (§6). |
| `-w /app` | `bash.opt.workdir` | WD: `C:/Program Files/Git/app` | unchanged | same as above |
| `--mount type=bind,source=$(pwd),…` | `bash.mount.bind-pwd` | M: `G:/…/proj` | `/mnt/g/…/proj` | |
| `--mount type=bind,source=/c/src,…` | `bash.mount.bind-c-src` | M: `C:/src` | `/mnt/c/src` | |
| `--mount type=bind,source=/var/run/docker.sock,…` | `bash.mount.bind-sock` | M: `C:/Program Files/Git/var/run/docker.sock` | **error** `MsysRootPath` | would otherwise be a silently wrong path |
| `docker volume create … --opt device=$(pwd)/data` | `bash.volume.create-bind` | V: `G:/…/proj/data` | `/mnt/g/…/proj/data` | |
| `docker cp ./file.txt c1:/tmp/` | `bash.cp.to-container` | `PUT …/archive?path=/tmp/` | n/a | `c1:/tmp/` is not damaged |
| `MSYS_NO_PATHCONV=1`, `-v /c/src:/app` | `bash.noconv.v.c-src` | B: `/c/src:/app` | `/mnt/c/src:/app` | R6.1 |
| `MSYS_NO_PATHCONV=1`, `-v $(pwd):/app` | `bash.noconv.v.pwd`, `bash.argconvexcl.v.pwd` | B: `/g/…/proj:/app` | `/mnt/g/…/proj:/app` | |
| same in `Proj Ü space` | `bash.noconv.v.pwd-space-nonascii` | B: `/g/…/Proj Ü space:/app` | `/mnt/g/…/Proj Ü space:/app` | |
| `MSYS_NO_PATHCONV=1`, `-v ~/src:/app` | `bash.noconv.v.tilde` | B: `/c/Users/<user>/src:/app` | `/mnt/c/Users/<user>/src:/app` | |
| `MSYS_NO_PATHCONV=1`, `-v .:/app` | `bash.noconv.v.dot` | B: `…\proj:/app` | `/mnt/g/…/proj:/app` | |
| `MSYS_NO_PATHCONV=1`, docker.sock (`/` and `//`) | `bash.noconv.v.docker-sock*` | B: verbatim | `/var/run/docker.sock:/var/run/docker.sock` | |
| `MSYS_NO_PATHCONV=1`, `--mount source=$(pwd)` | `bash.noconv.mount.bind-pwd` | M: `/g/…/proj` | `/mnt/g/…/proj` | |
| `MSYS_NO_PATHCONV=1`, `-w /app` | `bash.noconv.opt.workdir` | WD: `/app` | unchanged | |

### 5.3 docker compose

| Compose input | Capture | Field: sent | Wisp result | Notes |
|---|---|---|---|---|
| `- ./src:/app` | `*.compose.short` | B: `…\proj\src:/app:rw` | `/mnt/g/…/proj/src:/app:rw` | the same from PowerShell, cmd and Git Bash |
| `- .:/code:ro` | `*.compose.short` | B: `…\proj:/code:ro` | `/mnt/g/…/proj:/code:ro` | |
| `- ../proj/data:/rel-parent` | `*.compose.short` | B: `…\proj\data:/rel-parent:rw` | `/mnt/g/…/proj/data:/rel-parent:rw` | |
| `- 'C:\abs\win:/abs-back'` | `*.compose.short` | B: `C:\abs\win:/abs-back:rw` | `/mnt/c/abs/win:/abs-back:rw` | |
| `- c:/abs/fwd:/abs-fwd` | `*.compose.short` | B: `c:/abs/fwd:/abs-fwd:rw` | `/mnt/c/abs/fwd:/abs-fwd:rw` | |
| `- ~/cfg:/home-cfg` | `*.compose.short` | B: `C:\Users\<user>\cfg:/home-cfg:rw` | `/mnt/c/Users/<user>/cfg:/home-cfg:rw` | |
| `- ./src:/selinux:z` | `*.compose.short` | B: `…\proj\src:/selinux:rw,z` | translated, `:rw,z` kept | |
| `- /var/run/docker.sock:/var/run/docker.sock` | `*.compose.short` | B: `/var/run/docker.sock:/var/run/docker.sock:rw` | unchanged | |
| `- '\\wsl.localhost\Ubuntu\home\x:/unc'` | `*.compose.short` | B: verbatim + `:rw` | **error** `CrossDistro` (M1) | |
| `- named:/data` | `*.compose.short` | M (volume): `shortsyntax_named` | unchanged | |
| long syntax `type: bind, source: ./src` | `ps.compose.long` | M: `…\proj\src` | `/mnt/g/…/proj/src` | |
| long syntax with `read_only`, `propagation` | `ps.compose.long` | M: `ReadOnly`, `BindOptions.Propagation` | Source translated | `selinux: Z` dropped by compose |
| long syntax with `bind.create_host_path: true` | `ps.compose.long` | B: `…\proj\src:/create-host-path:rw` | translated | |
| long syntax `source: 'C:\abs\win'` | `ps.compose.long` | M: `C:\abs\win` | `/mnt/c/abs/win` | |
| `COMPOSE_CONVERT_WINDOWS_PATHS=1`, short syntax | `ps.compose.short-convert-windows-paths` | B: `/g/…/proj/src:/app:rw`, `/c/abs/win:…`, `/c/Users/<user>/cfg:…`; UNC unchanged | `/mnt/g/…`, `/mnt/c/…` | R6.1 |
| `COMPOSE_CONVERT_WINDOWS_PATHS=1`, long syntax | `ps.compose.long-convert-windows-paths` | M: `/g/…/proj/src`, `/c/abs/win` | `/mnt/g/…`, `/mnt/c/…` | |
| `secrets: s1: file: ./secret.txt` | `ps.compose.secrets` | M: `…\proj\secret.txt`, Target `/run/secrets/s1`, `ReadOnly` | `/mnt/g/…/proj/secret.txt` | `COMPOSE_CONVERT_WINDOWS_PATHS` does not apply |
| `configs: c1: file: ./config.txt` | `ps.compose.secrets` | M: `…\proj\config.txt`, Target `/c1` | `/mnt/g/…/proj/config.txt` | |
| `driver_opts: {type: none, o: bind, device: ./data}` | `ps.compose.volopts` | V: `…\proj\data` | `/mnt/g/…/proj/data` | resolved by compose |
| `driver_opts: {…, device: 'C:\abs\data'}` | `ps.compose.volopts` | V: `C:\abs\data` | `/mnt/c/abs/data` | |
| `driver_opts` without `driver:` | `ps.compose.volopts` | no `Driver` field; V: `/data` (PWD empty) | unchanged | absent `Driver` means `local` |
| `driver_opts: {type: cifs, device: //fileserver/share}` | `ps.compose.volopts` | V: verbatim | unchanged | |
| `- ${PWD}:/pwd` (PowerShell or cmd, `PWD` unset) | `ps.compose.pwd`, `cmd.compose.pwd` | nothing sent | n/a | compose fails: `invalid spec: :/pwd: empty section between colons` |
| `- ${PWD}:/pwd` (PowerShell, `$env:PWD` set) | `ps.compose.pwd-env-set` | B: `…\proj:/pwd:rw` | translated | |
| `- ${PWD}:/pwd` (Git Bash) | `bash.compose.pwd` | B: `G:/…/proj:/pwd:rw` | `/mnt/g/…/proj:/pwd:rw` | |
| `- ${PWD}:/pwd` (Git Bash, `MSYS_NO_PATHCONV=1`) | `bash.noconv.compose.pwd` | B: `/g/…/proj:/pwd:rw` | `/mnt/g/…/proj:/pwd:rw` | |
| project in `Proj Ü space` | `ps.compose.space-nonascii`, `bash.compose.space-nonascii`, `ps.compose.project-directory` | B: `…\Proj Ü space\src:/app:rw` | `/mnt/g/…/Proj Ü space/src:/app:rw` | |
| `compose run -v .:/extra -v ./src:/extra2 -v C:\src:/extra3` | `ps.compose.run-v` | B: `.:/extra:rw`, `./src:/extra2:rw`, `C:\src:/extra3:rw` | **error** `Relative` for the first two | not resolved by compose v2.23.3 |
| `build: .` | `ps.compose.build-legacy` | `POST /build`, compressed tar | n/a | |

## 6. Rejected forms and suggested error messages

Return `400` with `{"message": "<text>"}`. The CLI prints `Error response from daemon: <text>`. Use the moby prefixes:

- `invalid volume specification: '<spec>': ` for `Binds`
- `invalid mount config for type "bind": ` for `Mounts`
- `invalid volume option device '<value>': ` for volume options

Keep the original user spelling in the message.

| Error | Triggers | Message (suffix after the prefix) |
|---|---|---|
| `Empty` | an empty source | `host path is empty` |
| `Relative` | `.`, `./x`, `.\x`, `..\x`, `../x`; a bare name as a bind `Source` or `device` | `host path '<src>' is relative. Wisp cannot resolve it because it does not know your shell's working directory; use an absolute path such as "${PWD}\src" (PowerShell), "%cd%\src" (cmd) or "$(pwd -W)/src" (Git Bash). Upgrading the docker CLI also resolves './' paths client-side.` |
| `Tilde` | `~`, `~/x` | `host path '<src>' starts with '~', which only your shell can expand; use "$HOME\src" (PowerShell), "%USERPROFILE%\src" (cmd) or an absolute path` |
| `DriveRelative` | `C:`, `C:src` | `host path '<src>' is relative to the current directory of drive <X>:; use an absolute path such as <X>:\<rest>` |
| `MsysMangled` | `;` followed by a drive path (`…;C:\Program Files\Git\app`) | `the volume argument was rewritten by Git Bash/MSYS path conversion ('<spec>'). Run the command with MSYS_NO_PATHCONV=1, use "$(pwd -W)" for the host path, or prefix Linux paths with a double slash (//app, //var/run/docker.sock)` |
| `MsysRootPath` | a source under `C:\Program Files\Git\`, or under `C:\msys64\` or `C:\cygwin*\` outside `home\` (R4) | `host path '<src>' points into the Git for Windows/MSYS installation; Git Bash probably converted a Linux path such as /var/run/docker.sock. Use //var/run/docker.sock or set MSYS_NO_PATHCONV=1` |
| `UncShare` | `\\server\share…`, `//server/share…`, `\\?\UNC\…` | `host path '<src>' is a network share (UNC path); network shares cannot be bind-mounted. Copy the files to a local drive or use a cifs volume: docker volume create --driver local --opt type=cifs --opt device=//server/share --opt o=addr=server,username=... <name>` |
| `CrossDistro` | `\\wsl.localhost\<other>\…`, `\\wsl$\<other>\…` | `host path '<src>' is inside the WSL distro "<distro>"; bind mounts from other WSL distros are not supported yet. Move the files to a Windows drive or into the wisp distro (\\wsl.localhost\wisp\...)` |
| `NamedPipe` | `\\.\pipe\…`, `//./pipe/…`, `Mounts[].Type=npipe` | `named pipe mounts only work with Windows containers; Wisp runs Linux containers. To give a container access to the engine, mount /var/run/docker.sock:/var/run/docker.sock` |
| `DriveNotMounted` (runtime check, optional) | a translated `/mnt/<x>` that does not exist in the distro: mapped network drives, removable drives, `subst` | `drive <X>: is not available inside the wisp distro (network, removable and subst drives are not mounted automatically)` |

### Optional extra checks

These are not path translation. They give better messages for errors dockerd would report less clearly anyway.

- A target, `Config.Volumes` key or `WorkingDir` that starts with a known MSYS root (`C:/Program Files/Git/…`) gets the `MsysMangled` hint.
- A Windows-style target such as `C:\app` gets: `container path '<t>' must be an absolute Linux path; Wisp runs Linux containers`.

### Forms the CLI rejects itself

The proxy never sees these (§3.1): too many colons, empty sections, `--mount` without a target, unknown `--mount` keys, `volume-*` options on a bind, bad CSV.

## 7. How Docker Desktop handles this (research, not observed)

### Windows clients

- The Windows-side API proxy rewrites Windows host paths to the VM path `/run/desktop/mnt/host/<drive>/<path>`, with a lowercase drive letter.
- Users report that `/run/desktop/mnt/host/c/...` works directly, but only with a lowercase `c`. The VM mounts the Windows root filesystems under `/mnt/host/<drive>`, as described in Trend Micro's WSL2 escape write-up.
- compose-go's `COMPOSE_CONVERT_WINDOWS_PATHS` emits `/c/...` and states that the engine expects that form, so Docker Desktop also accepts `/c/...`.
- Wisp accepts all three forms (`C:\`, `/c/`, `/run/desktop/mnt/host/c/`) for compatibility.

### `docker inspect` and the daemon view

- Docker staff (for-win#6875): "inspect returns internal object states". For example, volume `Mountpoint` is the daemon's path, which is not resolvable from a WSL shell.
- A Docker captain on the forums says Docker Desktop "has to convert API calls", so `docker inspect` from the host shows a host folder while the daemon inside the VM holds a different JSON. In other words, Docker Desktop rewrites at least some response paths back.

### Clients inside WSL distros (WSL integration)

- The distro's `docker` talks to a Docker Desktop proxy inside that distro.
- `/mnt/c/...` paths are translated back to `C:\...`, and the docs note that a custom `[automount] root` is honoured.
- Paths inside the distro (`/home/...`) are bind-mounted by the proxy into `/mnt/wsl/docker-desktop-bind-mounts/<Distro>/<sha256(realpath)>`. That directory is visible to Docker Desktop's VM through the shared `/mnt/wsl`, and the engine receives that path. Users identify the hash as `realpath <path> | tr -d '\n' | sha256sum`, and stale hash directories cause file/dir mismatch bugs (for-win#9823).
- With the newer Docker VMM backend this is not available. Docker Desktop then refuses with: `Mount denied: /home/user/app is inside the WSL distro "Ubuntu".` Wisp's `CrossDistro` message mirrors this.

### Performance and file events

Binds from `/mnt/c` are slow and get no inotify events from Windows editors; Docker's docs recommend keeping sources in the Linux filesystem. This is #20.

## 8. Cross-distro paths (`\\wsl.localhost\Ubuntu\…`)

Facts:

- All WSL2 distros run in one VM, each in its own mount namespace.
- `/mnt/wsl` is a tmpfs that is shared between all distros: mounts made under it in one distro appear in the others.
- It is wiped by `wsl --shutdown`.

The Windows-side `\\wsl.localhost\<distro>\` path is a 9P share served by that distro's init. From inside `wisp`, it is reachable only through a Windows-side round trip.

### Options

| Option | How | Pros | Cons |
|---|---|---|---|
| **A. Shared bind mount (Docker Desktop's approach)** | Wisp's Windows service runs `wsl.exe -d <Distro> -u root -- sh -c 'mkdir -p /mnt/wsl/wisp-bind-mounts/<Distro>/<sha> && mount --bind <path> /mnt/wsl/wisp-bind-mounts/<Distro>/<sha>'`, then rewrites the source to `/mnt/wsl/wisp-bind-mounts/<Distro>/<sha>`. | Native ext4 speed. inotify works for changes made inside Linux. | The source distro must be WSL2 and running. The mount lives in that distro's namespace; when WSL idles the distro out, verify that the peer copy in `wisp` survives, or keep a small helper process alive there as Docker Desktop does. Bind mounts of single files go stale when the file is replaced (the for-win#9823 class of bugs). Needs cleanup and ref-counting per container. |
| B. drvfs/9P loop | `mount -t drvfs '\\wsl.localhost\Ubuntu' /mnt/xdistro/Ubuntu` inside `wisp` | No helper needed in the source distro. | Double 9P hop (Linux → Windows → Linux), slow, no inotify, odd permission mapping. Not recommended. |
| C. Reject in M1 | the `CrossDistro` error | Simple and honest. | Users who keep code in Ubuntu, which #20 recommends for speed, must use `\\wsl.localhost\wisp\…` or copy the files. |

**Recommendation:** C for M1, which is what the test matrix expects. Track A as a follow-up issue, with these steps:

1. Spike `mount --bind` into `/mnt/wsl` from a second distro and check whether it survives that distro's idle shutdown. This could not be tested here.
2. Name the mount directory `sha256` of the canonical path, as Docker Desktop does.
3. Add a lifecycle hook to unmount when the last container using the path is removed.
4. Only once A exists: the same mechanism serves Docker CLIs running inside other distros against Wisp's socket, whose `/home/...` paths are otherwise indistinguishable from `wisp`-local paths. Such clients need a per-distro endpoint so Wisp knows which distro a path belongs to. This is out of scope for #27, which covers Windows-side npipe clients only.

Paths into the Wisp distro itself (`\\wsl.localhost\wisp\home\x`) map directly to `/home/x` (R5.1).

## 9. Reverse mapping (display and responses)

### Display: Wisp UI, `wisp` CLI, logs

Deterministic and lossy:

| Daemon path | Display |
|---|---|
| `ROOT<x>` or `ROOT<x>/rest` (e.g. `/mnt/c/src`) | `X:\rest` (uppercase drive, backslashes, e.g. `C:\src`) |
| `/mnt/wsl/wisp-bind-mounts/<Distro>/<sha>` | `\\wsl.localhost\<Distro>\<original path>`, looked up in the registry of active cross-distro mounts (option A) |
| any other absolute Linux path | `\\wsl.localhost\wisp<path>`, or the Linux path marked "(wisp distro)" |
| volume `Mountpoint` (`/var/lib/docker/volumes/...`) | as is. It is a daemon detail, as in Docker Desktop. |

Original casing and separators are lost; only the drive letter case differs in practice. If exact display matters, store the original sources in a label at create time, for example `io.wisp.host-sources` as a JSON array of the original strings. Labels do not affect compose's `config-hash`.

### API responses

**M1 recommendation:** do not rewrite inspect and list responses. Return dockerd's `/mnt/c/...` view.

- Translation is idempotent, so tools that feed inspect output back into create keep working.
- Rewriting responses back to Windows paths, as Docker Desktop reportedly does, is optional and can be added later behind a setting. If added, it must cover all the response fields in §2, not just some of them.

**Do rewrite error messages.** When dockerd returns an error containing a translated path, append the Windows form. Example: `bind source path does not exist: /mnt/c/src (C:\src)`. This is cheap and helps users a lot.

## 10. Test matrix for #27

Configuration: `ROOT = "/mnt/"`, `SELF = "wisp"`.

- Inputs are literal strings; use Rust raw strings `r"..."`.
- `…` is never part of a test input. Every path below is complete.
- `Err(X)` names the `PathError` variant.

### 10.1 `translate_host_path`

| ID | Input | Expected |
|---|---|---|
| T01 | `C:\src` | `/mnt/c/src` |
| T02 | `c:/src` | `/mnt/c/src` |
| T03 | `c:\src` | `/mnt/c/src` |
| T04 | `C:\Users\SomeOne\SRC` | `/mnt/c/Users/SomeOne/SRC` |
| T05 | `C:\src\` | `/mnt/c/src` |
| T06 | `C:/src\sub` | `/mnt/c/src/sub` |
| T07 | `D:\data` | `/mnt/d/data` |
| T08 | `C:\` | `/mnt/c` |
| T09 | `C:/` | `/mnt/c` |
| T10 | `C:` | `Err(DriveRelative)` |
| T11 | `C:src` | `Err(DriveRelative)` |
| T12 | `G:\dev\workspaces\arellak\Wisp\.cache\research-paths\proj` | `/mnt/g/dev/workspaces/arellak/Wisp/.cache/research-paths/proj` |
| T13 | `G:\x\Proj Ü space` | `/mnt/g/x/Proj Ü space` |
| T14 | `C:\Users\Jürgen\Projekt ü 日本` | `/mnt/c/Users/Jürgen/Projekt ü 日本` |
| T15 | `C:\Users\me/src` | `/mnt/c/Users/me/src` |
| T16 | `C:\a\..\b` | `/mnt/c/b` |
| T17 | `C:\..\..\etc` | `/mnt/c/etc` |
| T18 | `C:\a\.\b` | `/mnt/c/a/b` |
| T19 | `C:\\a\\\\b` | `/mnt/c/a/b` |
| T20 | `C:\a;b` | `/mnt/c/a;b` |
| T21 | `Z:\share` | `/mnt/z/share` |
| T22 | `\\?\C:\src` | `/mnt/c/src` |
| T23 | `\\.\C:\src` | `/mnt/c/src` |
| T24 | `/c/src` | `/mnt/c/src` |
| T25 | `/C/src` | `/mnt/c/src` |
| T26 | `/g/dev/proj` | `/mnt/g/dev/proj` |
| T27 | `/c` | `/mnt/c` |
| T28 | `//c/src` | `/mnt/c/src` |
| T29 | `/run/desktop/mnt/host/c/src` | `/mnt/c/src` |
| T30 | `/host_mnt/c/src` | `/mnt/c/src` |
| T31 | `/mnt/c/src` | `/mnt/c/src` |
| T32 | `/var/run/docker.sock` | `/var/run/docker.sock` |
| T33 | `//var/run/docker.sock` | `/var/run/docker.sock` |
| T34 | `//tmp/x` | `/tmp/x` |
| T35 | `/home/user/src` | `/home/user/src` |
| T36 | `/mnt/wsl/shared` | `/mnt/wsl/shared` |
| T37 | `/cc/src` | `/cc/src` |
| T38 | `\\wsl.localhost\wisp\home\x` | `/home/x` |
| T39 | `//wsl.localhost/wisp/var/lib` | `/var/lib` |
| T40 | `\\wsl$\wisp\tmp` | `/tmp` |
| T41 | `\\WSL.LOCALHOST\WISP` | `/` |
| T42 | `\\wsl.localhost\Ubuntu\home\x` | `Err(CrossDistro { distro: "Ubuntu", path: "/home/x" })` |
| T43 | `\\wsl$\Ubuntu\home\x` | `Err(CrossDistro { distro: "Ubuntu", path: "/home/x" })` |
| T44 | `//wsl.localhost/Ubuntu/home/x` | `Err(CrossDistro { distro: "Ubuntu", path: "/home/x" })` |
| T45 | `\\wsl.localhost\Ubuntu` | `Err(CrossDistro { distro: "Ubuntu", path: "/" })` |
| T46 | `\\server\share\dir` | `Err(UncShare)` |
| T47 | `//server/share/dir` | `Err(UncShare)` |
| T48 | `\\?\UNC\server\share` | `Err(UncShare)` |
| T49 | `\\c\src` | `Err(UncShare)` |
| T50 | `\\.\pipe\docker_engine` | `Err(NamedPipe)` |
| T51 | `//./pipe/docker_engine` | `Err(NamedPipe)` |
| T52 | `.` | `Err(Relative)` |
| T53 | `./src` | `Err(Relative)` |
| T54 | `.\src` | `Err(Relative)` |
| T55 | `..\proj` | `Err(Relative)` |
| T56 | `../proj` | `Err(Relative)` |
| T57 | `src` | `Err(Relative)` |
| T58 | `~/src` | `Err(Tilde)` |
| T59 | `~` | `Err(Tilde)` |
| T60 | `G:\x\proj;C:\Program Files\Git\app` | `Err(MsysMangled)` |
| T61 | `C:\Program Files\Git\var\run\docker.sock` | `Err(MsysRootPath)` |
| T62 | `C:/Program Files/Git/var/run/docker.sock` | `Err(MsysRootPath)` |
| T63 | `c:\program files\git\app` | `Err(MsysRootPath)` |
| T64 | `C:\msys64\home\me` | `Err(MsysRootPath)` |
| T65 | `C:\Program Files\Gitea\data` | `/mnt/c/Program Files/Gitea/data` |
| T66 | (empty string) | `Err(Empty)` |

### 10.2 `translate_bind` (one `HostConfig.Binds` entry)

| ID | Input | Expected |
|---|---|---|
| B01 | `C:\src:/app` | `/mnt/c/src:/app` |
| B02 | `c:/src:/app` | `/mnt/c/src:/app` |
| B03 | `C:\src:/app:ro` | `/mnt/c/src:/app:ro` |
| B04 | `C:\src:/app:ro,Z` | `/mnt/c/src:/app:ro,Z` |
| B05 | `C:\src:/app:rshared` | `/mnt/c/src:/app:rshared` |
| B06 | `C:\src:/app:cached` | `/mnt/c/src:/app:cached` |
| B07 | `C:\src:/app:bogus` | `/mnt/c/src:/app:bogus` |
| B08 | `C:\:/c` | `/mnt/c:/c` |
| B09 | `C:/:/c` | `/mnt/c:/c` |
| B10 | `C::/c` | `Err(DriveRelative)` |
| B11 | `C:src:/app` | `Err(DriveRelative)` |
| B12 | `G:\w\Proj Ü space\src:/app:rw` | `/mnt/g/w/Proj Ü space/src:/app:rw` |
| B13 | `C:\src\:/app` | `/mnt/c/src:/app` |
| B14 | `/var/run/docker.sock:/var/run/docker.sock` | `/var/run/docker.sock:/var/run/docker.sock` |
| B15 | `/var/run/docker.sock:/var/run/docker.sock:rw` | `/var/run/docker.sock:/var/run/docker.sock:rw` |
| B16 | `//var/run/docker.sock:/var/run/docker.sock` | `/var/run/docker.sock:/var/run/docker.sock` |
| B17 | `//var/run/docker.sock://var/run/docker.sock` | `/var/run/docker.sock://var/run/docker.sock` |
| B18 | `mydata:/data` | `mydata:/data` |
| B19 | `mydata:/data:ro,nocopy` | `mydata:/data:ro,nocopy` |
| B20 | `src:/app` | `src:/app` |
| B21 | `volopts_relbind:/rel:rw` | `volopts_relbind:/rel:rw` |
| B22 | `./src:/app` | `Err(Relative)` |
| B23 | `.:/extra:rw` | `Err(Relative)` |
| B24 | `../proj:/app` | `Err(Relative)` |
| B25 | `..\proj:/app` | `Err(Relative)` |
| B26 | `~/src:/app` | `Err(Tilde)` |
| B27 | `\\wsl.localhost\Ubuntu\home\x:/app` | `Err(CrossDistro { distro: "Ubuntu", path: "/home/x" })` |
| B28 | `\\wsl.localhost\wisp\home\x:/app` | `/home/x:/app` |
| B29 | `\\server\share\dir:/app` | `Err(UncShare)` |
| B30 | `//server/share/dir:/app` | `Err(UncShare)` |
| B31 | `\\?\C:\src:/app` | `/mnt/c/src:/app` |
| B32 | `\\.\C:\src:/app` | `/mnt/c/src:/app` |
| B33 | `\\.\pipe\docker_engine:\\.\pipe\docker_engine` | `Err(NamedPipe)` |
| B34 | `//./pipe/docker_engine://./pipe/docker_engine` | `Err(NamedPipe)` |
| B35 | `G:\w\proj;C:\Program Files\Git\app` | `Err(MsysMangled)` |
| B36 | `.;C:\Program Files\Git\app` | `Err(MsysMangled)` |
| B37 | `C:\Program Files\Git\var\run\docker.sock;C:\Program Files\Git\var\run\docker.sock` | `Err(MsysMangled)` |
| B38 | `G:\w\proj;C:\Program Files\Git\app;ro` | `Err(MsysMangled)` |
| B39 | `\\wsl.localhost\Ubuntu\home\x;C:\Program Files\Git\app` | `Err(MsysMangled)` |
| B40 | `/c/src:/app` | `/mnt/c/src:/app` |
| B41 | `//c/src:/app` | `/mnt/c/src:/app` |
| B42 | `/g/w/proj:/pwd:rw` | `/mnt/g/w/proj:/pwd:rw` |
| B43 | `G:/w/proj:/app` | `/mnt/g/w/proj:/app` |
| B44 | `C:\src:C:\app` | `/mnt/c/src:C:\app` |
| B45 | `C:\src:app` | `/mnt/c/src:app` |
| B46 | `/home/user/src:/app` | `/home/user/src:/app` |
| B47 | `/mnt/c/src:/app` | `/mnt/c/src:/app` |
| B48 | `/run/desktop/mnt/host/c/src:/app` | `/mnt/c/src:/app` |
| B49 | `C:\Users\me\cfg:/home-cfg:rw` | `/mnt/c/Users/me/cfg:/home-cfg:rw` |
| B50 | `C:\Users\me/src:/app` | `/mnt/c/Users/me/src:/app` |

### 10.3 `HostConfig.Mounts[]` entries (JSON in → JSON out)

| ID | Input | Expected |
|---|---|---|
| M01 | `{"Type":"bind","Source":"C:\\src","Target":"/app"}` | `{"Type":"bind","Source":"/mnt/c/src","Target":"/app"}` |
| M02 | `{"Type":"bind","Source":"c:/src","Target":"/app","ReadOnly":true}` | Source `/mnt/c/src`, `ReadOnly` kept |
| M03 | `{"Type":"bind","Source":"C:\\src","Target":"/app","Consistency":"cached","BindOptions":{"Propagation":"rslave"}}` | Source `/mnt/c/src`, everything else byte-equal |
| M04 | `{"Type":"bind","Source":"./src","Target":"/app"}` | `Err(Relative)` |
| M05 | `{"Type":"bind","Source":"src","Target":"/app"}` | `Err(Relative)` |
| M06 | `{"Type":"bind","Source":"/var/run/docker.sock","Target":"/var/run/docker.sock"}` | unchanged |
| M07 | `{"Type":"bind","Source":"C:/Program Files/Git/var/run/docker.sock","Target":"/var/run/docker.sock"}` | `Err(MsysRootPath)` |
| M08 | `{"Type":"bind","Source":"\\\\wsl.localhost\\Ubuntu\\home\\x","Target":"/app"}` | `Err(CrossDistro { distro: "Ubuntu", path: "/home/x" })` |
| M09 | `{"Type":"bind","Source":"G:/w/proj","Target":"/app"}` | Source `/mnt/g/w/proj` |
| M10 | `{"Type":"bind","Source":"/g/w/proj","Target":"/app"}` | Source `/mnt/g/w/proj` |
| M11 | `{"Type":"bind","Source":"G:\\w\\proj\\secret.txt","Target":"/run/secrets/s1","ReadOnly":true}` | Source `/mnt/g/w/proj/secret.txt` |
| M12 | `{"Type":"bind","Target":"/app"}` | unchanged (no Source) |
| M13 | `{"Type":"volume","Source":"vol1","Target":"/data"}` | unchanged |
| M14 | `{"Type":"volume","Source":"vol1","Target":"/data","VolumeOptions":{"DriverConfig":{"Name":"local","Options":{"device":"C:\\data","o":"bind","type":"none"}}}}` | `Options.device` = `/mnt/c/data` |
| M15 | same as M14 with `"Name":""` | `Options.device` = `/mnt/c/data` |
| M16 | same as M14 with `"o":"addr=x"`, `"type":"cifs"`, `"device":"//x/share"` | unchanged |
| M17 | `{"Type":"npipe","Source":"\\\\.\\pipe\\docker_engine","Target":"\\\\.\\pipe\\docker_engine"}` | `Err(NamedPipe)` |
| M18 | `{"Type":"tmpfs","Target":"/tmp"}` | unchanged |
| M19 | `{"Type":"bind","Source":"C:\\src","Target":"C:\\app"}` | Source `/mnt/c/src`, Target unchanged |

### 10.4 `POST /volumes/create` bodies

| ID | `Driver` | `DriverOpts` (input) | Expected `device` |
|---|---|---|---|
| V01 | `local` | `type=none, o=bind, device=C:\data` | `/mnt/c/data` |
| V02 | absent | `type=none, o=bind, device=c:/data` | `/mnt/c/data` |
| V03 | `""` | `type=none, o=bind, device=G:/w/proj/data` | `/mnt/g/w/proj/data` |
| V04 | `local` | `type=none, o=bind, device=./data` | `Err(Relative)` |
| V05 | `local` | `type=none, o=rbind,ro, device=D:\x` | `/mnt/d/x` |
| V06 | `local` | `type=none, o=bind, device=/data` | `/data` (unchanged) |
| V07 | `local` | `type=none, o=bind, device=/c/abs` | `/mnt/c/abs` |
| V08 | `local` | `type=cifs, o=addr=fileserver,username=u, device=//fileserver/share` | unchanged |
| V09 | `local` | `type=nfs, o=addr=10.0.0.1,rw, device=:/export` | unchanged |
| V10 | `some-plugin` | `o=bind, device=C:\x` | unchanged (not the local driver) |
| V11 | `local` | `type=none, o=bind, device=\\wsl.localhost\Ubuntu\data` | `Err(CrossDistro { distro: "Ubuntu", path: "/data" })` |
| V12 | `local` | `type=tmpfs, device=tmpfs, o=size=100m` | unchanged |

### 10.5 End-to-end fixtures

Replay the real `bodyRaw` of these captures through the `RequestRewriter` and assert that the listed fields come out as in §5:

`ps.v.multiple`, `ps.compose.short`, `ps.compose.long`, `ps.compose.secrets`, `ps.compose.volopts`, `ps.compose.short-convert-windows-paths`, `ps.mount.volume-opt-device`, `bash.v.pwd` (expect a 400), `ps.compose.run-v` (expect a 400).

The JSON file contains each body verbatim.

### Mount-root watcher regression (GH-88)

On Windows 11 Pro 26300, WSL 3.0.5.0 and kernel 6.18.58.1-1, two live trials at af32513 used the production `follow_mount_root` function with a controlled engine-state channel. Each trial imported a new pinned Alpine 3.25.0 minirootfs into a disposable `wisp-test-backend-*` distro. No Docker engine was necessary.

1. Write `[automount]` and `root=/fixture/` on separate lines in the test distro's `/etc/wsl.conf`. Start the watcher in the running state with fresh default host paths. Require the observed root to become `/fixture/` within 30 seconds.
2. Repeat with three fresh watchers. Send the stopped state after 5 ms on each run to exercise the cancellation path. Finish with one more full read.
3. For each watcher close the channel and require its task to join within five seconds. Unregister the distro and inspect the remaining `wsl.exe` command lines for a matching read of `/etc/wsl.conf`.

Both trials met all bounds. The two full reads per trial returned the expected root and no matching child or fixture registration remained. Timing alone cannot establish that a child had started before each interruption. The deterministic Windows test `cancelling_a_capture_does_not_leave_the_child_running` in `wisp-platform` starts a long-lived fake child and checks its PID after cancellation. Adjacent tests cover normal exit and timeout.

## 11. Open questions and follow-ups

- **Cross-distro option A** (§8): does a bind mount under `/mnt/wsl` survive the source distro idling out? Needs a spike with a throwaway distro.
- **Newer clients**: re-run the harness with docker CLI 27+ and compose 2.3x+/5.x. Expected outcome: fewer relative paths reach Wisp, with no new forms.
- **`rshared` / `rslave` propagation** on `/mnt/c` binds: drvfs mounts are probably private, so dockerd may refuse `rshared`. Verify once the engine runs.
- **`DriveNotMounted` check**: needs a cached list of `/mnt/*` entries from the distro, or `GetDriveTypeW` on the Windows side.
- **Response rewriting for Docker Desktop parity** (§9): defer until a client is found that depends on it.

## Sources

- docker/cli `opts.go` (relative bind handling, seccomp inlining): https://github.com/docker/cli/blob/master/cli/command/container/opts.go
- docker/cli `opts/mount.go` (`--mount` keys, relative `source`): https://github.com/docker/cli/blob/master/opts/mount.go
- compose-go `convertVolumePath` / `COMPOSE_CONVERT_WINDOWS_PATHS`: https://github.com/compose-spec/compose-go/blob/main/loader/loader.go and https://docs.docker.com/compose/how-tos/environment-variables/envvars/
- Docker Desktop WSL docs (path translation, `Mount denied … inside the WSL distro`): https://docs.docker.com/desktop/features/wsl/ and https://docs.docker.com/desktop/features/wsl/best-practices/
- Docker Desktop bind mounts from distros (`/mnt/wsl/docker-desktop-bind-mounts/<distro>/<sha256>`): https://github.com/docker/for-win/issues/9823
- Daemon view in inspect, `/mnt/wsl` side effects: https://github.com/docker/for-win/issues/6875
- Response conversion and the daemon view: https://forums.docker.com/t/mounting-path-on-wsl2/143473 and https://forums.docker.com/t/why-does-docker-inspect-show-a-mountpoint-which-is-different-from-where-my-volume-directory-actually-resides-on-the-host/150264
- `/run/desktop/mnt/host/c` in practice (lowercase drive): https://help.nextcloud.com/t/your-guide-to-nextcloud-all-in-one-on-windows-10-11/153416/2 and https://forums.docker.com/t/how-to-make-a-file-available-to-a-plugin/139173
- Docker Desktop VM mounts host drives under `/mnt/host/<drive>`: https://www.trendmicro.com/vinfo/br/security/news/virtualization-and-cloud/cracking-the-isolation-novel-docker-desktop-vm-escape-techniques-under-wsl2
- `/mnt/wsl` shared between distros: https://randombytes.substack.com/p/wsl-and-cross-distro-mounts and https://learn.microsoft.com/windows/wsl/wsl-config
