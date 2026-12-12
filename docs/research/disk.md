# Engine disk: sparse VHDX, trim and compaction

Status: findings of #40, 2026-12-11, WSL 3.0.5, kernel 6.18.58.1, Windows 10.0.26300. Mitigates #35. All runs used disposable `wisp-test-disk-*` distros; nothing ran `wsl --shutdown`.

## What Wisp does

| When | What |
|---|---|
| `wsl --import` | `wsl --manage <distro> --set-sparse true`; it fails with `ERROR_SHARING_VIOLATION` (below), so wispd sets `FSCTL_SET_SPARSE` on its own `ext4.vhdx` directly. |
| Engine running | Every 6 h `trim` through the agent (`FITRIM` on `/`); online discard already returns most freed blocks at once. |
| Idle stop (#37) | `trim` before the distro stops, while Docker requests still pass (#91). Only the stop itself holds requests. |
| Engine start | A warning in the log when the drive that holds the VHDX has less than 10 GiB free (or less than a tenth of a drive under 100 GiB), and one when the disk is not sparse yet. |
| `wisp disk usage` | VHDX allocated size vs. file size, sparse mode, free space of the drive, ext4 usage, `docker system df` and warnings (low space, not sparse, slack ≥ 2 GiB). |
| `wisp disk trim` | `trim` on the running engine, with the allocated size before and after. |
| `wisp disk compact` | Sparse disk: `trim`. A stopped engine is started for it and stopped again, unless a Docker client used it meanwhile. Not sparse: trim, then stop the engine, `wsl --manage --compact`, sparse mode and start it again as one engine operation (#90). The CLI asks first and lists the running containers (`--yes` skips the question). When the engine was stopped as it looked, it asks wispd not to stop a running engine (`running_engine = "keep"`, IPC 1.4); if a lazy start came first, wispd answers `conflict` and the CLI asks then. Refused with `engine_busy` while the engine starts or stops. |

An install from before #40 has a disk that is not sparse. It is compacted once, by `wisp disk compact` only, and not at an engine stop: `wsl --manage --compact` takes seconds per GiB and keeps the engine stopped, so inside a stop it held every Docker request of an idle stop and could make `wisp stop` run into its 5 min IPC deadline (#91). At the next engine start (or a later explicit stop) the compaction would hold the starting client just the same. wispd logs a warning at each engine start and `wisp disk usage` shows one until the disk is sparse.

While the compaction runs, the engine's operation lock is held from the stop to the restart (`EngineHost::with_stopped`). A Docker client that starts the engine lazily meanwhile waits for it, or gets HTTP 503 once `engine.start_timeout` has passed; the start still happens after the compaction.

Sparse mode is the file's `FILE_ATTRIBUTE_SPARSE_FILE`; WSL keeps no other record of it (the Lxss key has no sparse value), so the attribute is the state Wisp reads.

## Findings

### `--set-sparse` needs the whole VM gone

- Right after `wsl --import` the VM holds the new VHDX: `--set-sparse true` fails with `Wsl/Service/ERROR_SHARING_VIOLATION`. It succeeded 57 s later, when the idle VM shut down.
- After `wsl --terminate <distro>` the VHDX stays attached as long as the VM runs. With a second test distro keeping the VM up, `--set-sparse` still failed 144 s after the terminate; alone, it succeeded 62 s after the terminate (VM idle timeout).
- So retrying "after the distro stopped" only works when no other distro runs, which Wisp cannot require. Releasing the disk otherwise needs `wsl --shutdown`, which would stop every distro of the user.
- `FSCTL_SET_SPARSE` through a handle opened with only `FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES` works while the VM holds the file: share modes do not cover attribute access. It needs no administrator rights on the user's own file (measured in an elevated session; the call itself only needs write-attribute access).
- `wsl --manage --compact` detaches the disk from a running VM; afterwards `--set-sparse` works.

### Freed blocks go back at delete time

- WSL mounts the distro's root ext4 with `discard`, so every delete sends discards right away. On a sparse VHDX NTFS frees the ranges at once.
- Manual run, 500 MiB of random data in a file: allocated 796 MiB → 348 MiB right after `rm` (no fstrim); `fstrim` afterwards released 1 MiB more. `fstrim -v` reported 1,080,313,769,984 bytes "trimmed": after a mount ext4 discards all free space of the 1 TiB virtual disk once, so this number says nothing about the host file.
- Control, not sparse: 300 MiB → 812 MiB after writing 500 MiB, and still 812 MiB after `rm` and `fstrim`.

### ext4 metadata stays allocated

- `docker import` of a 500 MiB image, then `docker rmi`, `docker image prune -f` and a trim, on fresh sparse disks: 199, 224, 20, 108 and 128 MiB stayed allocated above the starting size in five runs, while ext4's used space was back at its starting value (234 MiB) every time.
- The rest is ext4 metadata that the import touched for the first time: the journal (about 1.3 GiB on the 1 TiB filesystem WSL creates; `/proc/fs/jbd2/<dev>-8/info` reports transactions of up to 87,381 blocks) and inode tables are never free, so they are never discarded. Creating and deleting 20,000 empty files three times grew the allocation by 54, 44 and −15 MiB with the used space unchanged; a following 300 MiB write and delete was released completely.
- The residue is bounded by the size of those areas and does not grow with every cycle, so it matters on a fresh disk and fades on a used one.
- Remounting `/` with `nodiscard` and relying on `fstrim` alone did not help: 13 and 128 MiB stayed in two runs. Wisp keeps WSL's online discard.

### Sparse mode only helps for blocks freed after it was set

- A disk that was not sparse while data was deleted keeps the space: the VHDX marks those blocks unmapped but the file keeps them. Setting sparse and trimming afterwards (even after a remount, which trims all free space again) released nothing (812 MiB → 811 MiB).
- New writes reuse those file ranges first (writing 500 MiB again kept the file at 812 MiB), and freeing them then shrinks the file (→ 363 MiB). So the old slack decays, but only by reuse.
- That is why an old disk is compacted once before it becomes sparse: `wsl --manage <distro> --compact` shrank such a file from 809 MiB to 298 MiB in 12 s while another distro kept the VM running.
- `wsl --manage --compact` refuses sparse disks: `ERROR_VIRTUAL_DISK_LIMITATION` ("must not be sparse"). Sparse disks do not need it.

### Compaction options

| Option | Admin | Notes |
|---|---|---|
| Sparse VHDX + discard/`fstrim` | no | Default. Returns space as it is freed. |
| `wsl --manage <distro> --compact` | no (the WSL service does the work) | Distro stopped, VHDX not sparse; detaches the disk. Used by `wisp disk compact`, once per old install. Not verified from a non-elevated session (this machine's shell is elevated). Missing in older WSL builds (`E_INVALIDARG` → Wisp names the alternatives). |
| `Optimize-VHD -Mode Full` | yes | Needs the Hyper-V PowerShell module (not on Home) and the disk detached, i.e. no distro running or `wsl --shutdown`. Not implemented. |
| `diskpart` → `select vdisk` → `attach vdisk readonly` → `compact vdisk` | yes | Disk detached as above. Not implemented. |

Both admin paths need the VM to release the disk, which for a disk WSL keeps attached means `wsl --shutdown`. Wisp does not do that; the user can run them by hand if `wisp disk compact` fails.

## Measurements (`crates/wispd/tests/disk_wsl.rs`)

`WISP_TEST_DISTRO_TARBALL=dist\wisp-distro-0.1.0.tar.gz cargo test -p wispd --test disk_wsl -- --ignored --nocapture`, with `WISP_TEST_FILL_MIB` for the image size. wispd installs the engine into a `wisp-test-disk-*` distro, `docker import`s an image of random data, deletes it with `docker rmi` and `docker image prune -f`, and calls `disk_trim`; then it makes the disk non-sparse (`--compact` to detach it, `--set-sparse false`), repeats the fill and calls `disk_compact`. Allocated sizes from `GetCompressedFileSizeW`:

| Image | After install | With image | After delete (online discard) | After `disk_trim` | Released |
|---|---|---|---|---|---|
| 500 MiB | 291 MiB (sparse, set directly) | 791 MiB | 447 MiB | 446 MiB (1.1 s) | 344 MiB |
| 2048 MiB | 291 MiB (sparse, set directly) | 2339 MiB | 604 MiB | 603 MiB (1.9 s) | 1736 MiB |

The 2 GiB case meets #35's criterion (at least 1.5 GB less on disk). Not sparse, the same fill and delete left the file at 1080 MiB and 4426 MiB; `disk_compact` (trim, stop, `wsl --manage --compact` (then in `halt`), `--set-sparse true`, start) brought it to 302 MiB and 305 MiB, sparse.

Online discard made a separate trim after every Docker prune event unnecessary in these trials.

## Moving the disk

After stopping containers, run `wisp shutdown`, then `wisp disk move D:\Wisp`. Choose a new directory on a local drive with an existing parent. The CLI holds the daemon endpoint during the move to exclude lazy starts. It checks the source registration, requires a stopped distro and delegates the move to `wsl --manage wisp --move`. No export, unregister or registry edit is involved. Start Wisp again and check the new path with `wisp disk usage`.

On Windows 11 Pro 26300 with WSL 3.0.5.0, the shared VM retained the disk after terminating the test distro. WSL returned `ERROR_SHARING_VIOLATION` and left an empty destination directory. A fresh Alpine import that had never launched also failed, including a retry four seconds later. Wisp verifies that the VHDX and registration are both still at the source before reporting that the disk is attached. Leave the original disk alone. Retry with a new destination after the VM has released the disk. Wisp never shuts down the shared VM to force a move.

On 2026-12-12 the two disposable Alpine tests passed the recovery path, both before first boot and after stop. The tests checked the registration, disk location and state file, then booted the distro and read data. Both registrations were removed. Exporting a stopped test disk with `--vhd` also returned a sharing violation on this host.

The [engine relocation test](../../tests/integration/README.md#move-a-stopped-engine-and-upgrade-it) then passed on Windows x64 with WSL 3.0.5.0 and Docker 29.10.2. After stopping the disposable engine, the test used `--manage --compact` on that distro to release the disk. WSL can release a sparse disk even when it refuses compaction. This preparation belongs to the test. The CLI itself only requests the move.

`wisp disk move` relocated the disk from C: to a fresh directory on G: containing a space. The old VHDX was gone, the new one existed and both the registration and the single saved path matched the destination. A fresh backend upgraded the distro and started the engine. The Docker API still listed the named volume and the marker read back as `kept`. The test took 62.25 seconds including cleanup. The shared VM stayed running.

The per-distro location file in the Wisp state directory normally contains one path. During a move it contains both paths. After an interruption Wisp requires exactly one disk at the registered location before starting. If the registration and disk disagree, preserve both directories and the state file for recovery. See [WSL issue 40716](https://github.com/microsoft/WSL/issues/40716).
