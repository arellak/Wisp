# Fast Windows bind mounts and file change events (GH-74)

**Result.** File events: an event bridge in wispd brings saves from Windows to inotify watchers in containers in about 50 ms (vite 6.3.5, median of 10). Without it, watchers see nothing. It is on by default (`mounts.file_events = "auto"`, [config.md](../config.md#windows-bind-mounts)). `npm install` speed: keeping `node_modules` in a named volume makes `npm ci` on a `C:\` project about as fast as on the engine's own disk (5.6 s against 19.3 s on the plain `C:\` bind). No sync engine was built.

[M] marks a measurement from this note, [S] a cited source, and [I] an inference.

## Setup

- Machine: Windows 11 Pro 10.0.26300, WSL 3.0.5.0, kernel 6.18.58.1-1.
- Engine: a disposable `wisp-test-fe-*` distro from `wisp-distro-0.1.1`, with Moby 29.10.2 and a temporary `WISP_HOME`. It was unregistered afterwards.
- Images: `node:22-alpine`, which runs npm 10 and node 22; `alpine:3.22` for `inotifywait`.
- Test projects were in `%TEMP%` on `C:\`. Windows Defender real-time protection was on, as on a normal developer machine.
- [M] The drive mount inside the distro is `9p` with `aname=drvfs;…;metadata;cache=0x5;…;trans=fd`. That is WSL's Plan 9 file server over a socket, with mmap caching and no metadata cache.

## 1. File change events

### Baseline: nothing arrives

[M] The test bind-mounts `C:\…\proj` into a container and starts a watcher there.

| Watcher | Change from Windows | Change inside the container, in a subdirectory |
|---|---|---|
| `inotifywait -m -r` on the mount | none | not tested |
| node `fs.watch` (libuv inotify) on `/proj/src` | none | **none** |
| node `fs.watch` on the mount root `/proj` | none | `rename` + `change` |
| vite 6.3.5 dev server (chokidar), 3 trials, 10 s timeout | change, add and unlink all missed | – |

A Windows save produces no Linux event, which is expected ([microsoft/WSL#4739](https://github.com/microsoft/WSL/issues/4739), open since 2019) [S]. The second finding is new to Wisp's docs: on this kernel's drive mount, a watch on a subdirectory also misses changes made **inside** the VM. Only the mount's root works.

**Why** [M][I]: without a metadata cache, 9P drops a directory's dentry as soon as nothing uses it, and the next lookup builds a new inode. An inotify watch holds the old inode, so later lookups reach a different one. The bind mount's root stays in use by the mount itself, which is why it works. The test that confirms this:

- A process in the distro holds `src` and `sub/deep` open (`exec 3<dir`) before the container's watcher starts.
- A `chmod` from the distro then reaches the container's watches on those directories (`W /proj/src change main.js`, `W /proj/sub/deep change f.js`).
- Windows can still rename a held directory, so holding it does not lock it.
- A held directory that Windows deletes and re-creates reads correctly from the distro and from containers. The 9P server resolves it again by path.

### Options

| Option | Status on WSL today | Verdict |
|---|---|---|
| **Event bridge**: wispd watches with `ReadDirectoryChangesW` and the agent touches the path in the VM | Works, measured below | **Implemented** |
| virtiofs for drive mounts | [drvfs.md](https://github.com/microsoft/WSL/blob/master/doc/docs/technical-documentation/drvfs.md) lists `plan9`, `virtio-plan9` and `virtiofs` mount types, chosen through `.wslconfig` [S]. Opt-in only; the default is Plan 9 over a socket ([boxofcables.dev](https://boxofcables.dev/wsl2-per-device-swiotlb-pools-for-virtiofs-and-virtioproxy)) [S]. A per-mount `transport=` option is an unmerged PR ([microsoft/WSL#40608](https://github.com/microsoft/WSL/pull/40608)) [S]. | Not tested: switching needs a global `.wslconfig` change that would affect every distro (#34). [I] virtiofs alone does not deliver Windows-side changes as inotify events either. |
| Bidirectional sync (Mutagen-style) for selected mounts | Would make `node_modules` and watching native | Not built. A second copy of the project, with conflict rules and a sync process, is far more than the measured gap needs. The named-volume workaround below gets ext4 speed for dependencies today. |
| Caching layer for `node_modules` | The same effect as a named volume, automated | Not built; the documented volume covers it. |
| vsock FUSE file server served by wispd ([ADR-013](../adr/013-vm-backend.md) option C) | Would replace 9P for both speed and events, and serve the HCS backend too | Still the long-term fix. The bridge does not preclude it. |

### The bridge

1. **Following containers.** wispd follows dockerd's `create`, `start`, `die` and `destroy` events over its engine transport. It lists the containers that are created, running, restarting or paused, and keeps their bind sources under the drive mount root (`/mnt/<drive>/…`). A source inside another one is covered by the outer one.
2. **Holding directories open** (`watch_mounts`, agent protocol 1.4). For each source, the agent opens directories with `openat2(O_PATH, RESOLVE_NO_SYMLINKS)` and keeps them open, so each directory keeps one inode. It skips `node_modules` and `.git`. The [descriptor budget](../agent-protocol.md#file-events) can limit coverage before the 20,000 directory cap. The agent starts at container creation, before the dev server sets its watches.
3. **Watching on Windows.** wispd watches each source with a recursive `ReadDirectoryChangesW` (the `notify` crate, which wisp-core already used). It drops changes under `node_modules` and `.git`.
4. **Touching** (`file_events`). After 30 ms of coalescing, wispd sends the changed paths, plus the parent directory for a create, delete or rename. More than 512 paths become directory notifications. If these overflow too, or the 1,024-entry Windows queue fills, wispd signals the active source roots in batches of at most 512 paths. It leaves room for new saves during a long rescan. The agent first holds any new directory open, then `chmod`s every path to its current mode through the opened descriptor. That raises `IN_ATTRIB`, which libuv, and so node's `fs.watch`, chokidar, vite and webpack, reports as a change. Content and times stay unchanged.
5. **Echo suppression.** The touch makes Windows report the path again. wispd remembers each sent path's last write time and size (on Windows) for 5 s, and drops a notification that finds them unchanged. A real save always changes the last write time.
6. **Release.** When the last container using a source stops, the agent closes its directories and wispd stops watching. With no such containers, wispd holds only dockerd's event stream: no watcher and no timer.

Why `chmod` [M]: any change of attributes through 9P makes Windows send a change notification, which is why the echo suppression is needed. `utimensat` with both times raises `IN_ATTRIB` too. But it must write the times back, and a save that lands between the read and the write would get an old last write time. BusyBox `touch -r` even rounded the time to seconds. Setting only the last write time raises `IN_MODIFY` and has the same race. Setting only the access time raises `IN_ACCESS`, which libuv does not watch. `chmod` to the current mode has no such race. With the distro's `metadata` mount option, it stores the mode as WSL metadata on the Windows file.

### Measurements with the bridge [M]

Latency is from the Windows write returning to vite's `watcher.on('all')` line, read through `docker logs -f`. It includes the log path.

| Event | Without the bridge | With the bridge, median (range), n = 10 |
|---|---|---|
| Save of `src/main.js` (change) | never, 3/3 missed in 10 s | **46 ms** (42–57) |
| New file `src/new.js` (add) | never | **55 ms** (49–64) |
| Delete (unlink) | never | **155 ms** (148–158) |

- **Container restarts.** Five restarts of the dev server container, each followed by one trial: change 41–49 ms, add 48–68 ms, unlink 145–161 ms. The pins are released at `die` and taken again at `start`.
- **Deep trees.** With 300 more directories (313 pinned), saves three levels deep arrived in 42–56 ms.
- **Bursts.** 2,000 files in 20 new directories, written from Windows in 2.0 s, gave 2,021 vite `add` events. The last arrived 4.9 s after the first write, in 23 requests.
- **No feedback loop.** 30 bridged operations gave exactly 30 requests, and none followed in the next 10 s.
- **Setting off.** `wisp config set mounts.file_events off` released the pins at once, and vite missed every event again.
- **Idle cost.** wispd used 47 ms of CPU in 30 s with a bind container running and no changes. With no bind container it used 63 ms. The difference is noise from wispd's other monitors. The handle count stayed the same.
- **`npm ci` on the bind with the bridge on:** 17.4 s median against 19.3 s without. That is within the noise, and 0 requests were sent because `node_modules` is skipped.

### Limits

- **Start race.** The directories must be held open before a watcher sets its watch. Holding 313 directories took longer than a node script that watched three directories within 2 ms of starting. It missed the directory that is pinned last, in 3 of 3 runs, while vite, which starts after about 400 ms, never missed one. The relay now holds `POST /containers/{id}/start` (also the start step of `docker run` and `docker compose up`) for a container with drive bind sources until `watch_mounts` has answered, for at most 2 s; then the start goes ahead with a warning. Other starts are not held. The live rerun of this case with the hold is still to be recorded.
- **Turning the bridge on while a dev server runs** does not reach that server's existing watches. Restart it.
- Changes under `node_modules` and `.git` are not bridged. Polling still works for those.
- A directory that Windows deletes and re-creates keeps the watcher's old watch. On native Linux, a watcher would get `IN_DELETE_SELF` and watch it again.
- A container's own writes into the bind source come back as touches. That is one extra `IN_ATTRIB` per path, coalesced.
- When Windows drops notifications (a 64 KiB buffer overflow), wispd touches the source roots and logs a warning. Changes deeper in the tree can be missed.

## 2. `npm install` speed

[M] `npm ci --prefer-offline --no-audit --no-fund` with a warm npm cache in a named volume, so the network is excluded. The project is fixed: express 4.21.2, react and react-dom 18.3.1, `@vitejs/plugin-react` 4.4.1, eslint 9.27.0, typescript 5.8.3 and vite 6.3.5, with a committed lockfile. That is 175 top-level packages, 4,211 files and 82 MB in `node_modules`. Time is measured inside the container. Each layout ran 3 times, each in a fresh container with `node_modules` emptied first.

| Project location | Runs (ms) | Median | vs. `C:\` bind |
|---|---|---|---|
| `C:\` bind mount (`-v C:\…\proj:/proj`) | 19,324 / 20,574 / 18,565 | **19.3 s** | 1.0× |
| `C:\` bind, `node_modules` in a named volume | 6,980 / 5,508 / 5,643 | **5.6 s** | 3.4× faster |
| Named volume | 7,140 / 6,959 / 6,462 | 7.0 s | 2.8× faster |
| Distro ext4 (bind of `/root/…`) | 6,709 / 6,688 / 5,966 | 6.7 s | 2.9× faster |

The split layout keeps the sources on `C:\` with working file events and puts the dependency tree on ext4. It matches the engine's own disk within run-to-run noise. Its first run included creating the volume's contents. The trade-off: `node_modules` is not visible on Windows, so editors resolve types from a Windows-side install or through the container. That is the [FAQ](../guide/faq.md#why-is-my-bind-mount-slow) recommendation.

## Reproduce

1. Start an isolated wispd with a disposable distro, a temporary `WISP_HOME` and a unique Docker pipe, as described in [tests/integration](../../tests/integration/README.md).
2. Copy the `package.json` above into a `C:\` directory and create the lockfile once in a named volume.
3. Time `npm ci` in each layout.
4. For events, run `npx vite` in the container with a plugin that logs `server.watcher.on('all')`. Save a file from Windows and time the log line.
5. Unregister the distro afterwards.
