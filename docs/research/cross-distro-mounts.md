# Can Wisp mount a project from a second WSL distro? (GH-72)

**No automatic mount. Keep the cross-distro rejection.** A Windows UNC name identifies a distribution and a path. The path alone would resolve inside the engine's own root. Neither UNC spelling made the source tree appear under the reader's `/mnt/wsl`. Translating either to a local Linux path risks using unrelated files.

## Disposable test on Windows

WSL 3.0.5.0, kernel 6.18.58.1-1, two new WSL 2 imports of the SHA256-checked Alpine 3.25.0 x86_64 minirootfs from [the distro pins](../../distro/versions.toml). The source was `wisp-test-source-65d9251b09` and the observer was `wisp-test-reader-65d9251b09`. Both were unregistered after the test. No engine was started and the shared mount tree was left unchanged.

1. In the source, as root with umask 077, create a unique directory in `/tmp` and a small marker containing the run ID. Record the mode and owner with `stat`.
2. In each distro, read `/proc/self/ns/mnt` and the `/mnt/wsl` line in `/proc/self/mountinfo`. Compare the namespace, device and propagation fields.
3. On Windows, read the marker via `\\wsl.localhost\<source>\tmp\<directory>\marker` and `\\wsl$\<source>\tmp\<directory>\marker`. Check the content against the ID.
4. In the observer, look for the file at the same absolute guest path and at `/mnt/wsl/<source>/tmp/<directory>/marker`. Both checks returned absent. Both Windows reads matched.

| Observation | Source | Observer |
| --- | --- | --- |
| Mount namespace | 4026532485 | 4026532503 |
| `/mnt/wsl` | tmpfs, device 0:34, shared:1 | tmpfs, device 0:34, shared:1 |

## What a real integration would require

The two mounts belong to one [shared peer group](https://man7.org/linux/man-pages/man7/mount_namespaces.7.html). Linux propagates child mount events between peers. That makes an explicit source-side bind plausible, with a serious limitation. Exporting a project there could expose it to **other peers too**. This experiment deliberately did not publish a mount into the shared VM.

A source-side operation would have to resolve and authorize a selected directory in its own namespace, create an export, verify identity from the reader and release the export after the final container exits. That needs source cooperation. Whether a long-lived helper is needed across source idle shutdown remains unverified. A single-file bind can continue to point at the old inode after an editor replaces the file. Test that separately. Wisp has no permission to start arbitrary user distros during path rewriting.

Windows' [9P access to Linux files](https://devblogs.microsoft.com/commandline/whats-new-for-wsl-in-windows-10-version-1903/) is a host route. It uses [the distro's default user](https://learn.microsoft.com/en-us/windows/wsl/file-permissions/#accessing-linux-files-from-windows-using-wsl). Root was the default in these fresh imports. Windows success with a mode 0600 marker does not imply access as another user. A Windows helper could read an explicitly approved UNC tree and serve it to the guest. The resulting additional hop, file events, identity mapping and write semantics require separate tests. No guest-side UNC remount was established.

## Cost of crossing the host boundary

In the source distro, a BusyBox shell opened and read one small marker 500 times per trial. Each trial used shell redirection and `read -r`, timed with `/proc/uptime` at 10 ms resolution. A copy with the same ID lived on the workspace drive under a temporary Wisp home.

| Path | Mode and UID:GID | Three runs (seconds) | Median |
| --- | --- | --- | --- |
| Source `/tmp` | 0600, 0:0 | 0.03, 0.04, 0.03 | 0.03 s |
| Host `/mnt/g` | 0777, 0:0 | 2.90, 3.31, 3.32 | 3.31 s |

This measures repeated opens on this busy machine. The Windows drive was G, using the same class of [cross-filesystem path](https://learn.microsoft.com/en-us/windows/wsl/filesystems) as `/mnt/c`. The numbers do not estimate a two-hop proxy, a shared bind or a full build. The displayed Windows mode is a projection and does not override Windows ACLs.

Keep [translation rule R5.2](path-translation.md) for both aliases. Reconsider only after a scoped sharing design has tests for read-only access, user identity, directory and single-file replacement, nested mounts, source stop/restart, cleanup and concurrent containers. Compare it with the backend-neutral file service proposed in GH-74.
