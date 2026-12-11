# `wisp` distro recipe

The `wisp` WSL distro runs the Docker engine. Its contents are fixed by [ADR-010](../docs/adr/010-distro-image.md):

- Alpine minirootfs
- the upstream static Moby binaries
- a few apk packages
- `wisp-agent` as the supervisor

There is no OpenRC and no systemd.

`cargo xtask build-distro` turns this directory into `dist/wisp-distro-<version>.tar.gz`. It runs on a Windows machine with WSL2 and needs no Docker.

## Layout

| Path | Purpose |
|---|---|
| `versions.toml` | Every pinned input: Alpine minirootfs and Moby bundle (URL + SHA256), apk repositories and package versions, and the distro version. |
| `setup.sh` | Runs as root inside the throwaway build distro. It installs packages and binaries, copies the overlay and strips the image. |
| `rootfs/` | Files copied verbatim into the image (mode 0644, owned by root). |
| `rootfs/etc/wsl.conf` | No systemd, automount with `metadata`, interop off, generated `resolv.conf`, root as the default user. |
| `rootfs/etc/docker/daemon.json` | The default dockerd config: overlay2, `local` log driver with size limits, containerd snapshotter off. `wisp-agent serve` overwrites it at each engine start with its defaults, the user's `docker.daemon` overrides and the keys it manages (`hosts`, `containerd`, `cgroup-parent`, the cgroup driver); see [docs/agent-protocol.md](../docs/agent-protocol.md). |
| `rootfs/etc/wisp-release` | Template. `setup.sh` fills in the distro, Alpine, Moby and agent versions plus the commit and commit date. |

## What the build does

1. It downloads the minirootfs and the Moby bundle into `.cache/downloads/` and checks them against the SHA256 in `versions.toml`. A cached file is reused while its hash matches.
2. It cross-builds `wisp-agent` on the host for `x86_64-unknown-linux-musl` with `cargo zigbuild --profile release-agent`. This is the option ADR-008 leaves open. `--agent <path>` uses a prebuilt binary instead. If `zig` is not on `PATH`, xtask asks Python for the binary of the `ziglang` pip package.
3. It imports the minirootfs as `wisp-build-<random>` with `wsl --import --version 2`. The install directory is under `.cache/build/`.
4. It streams `setup.sh`, a generated `build.env`, `inputs.sha256`, the Moby bundle, the agent and `rootfs/` into the distro as a tar on stdin. Nothing is read through `/mnt/<drive>`, so the build does not depend on WSL drive automounting or on the drive the repo lives on.
5. It runs `setup.sh`, which:
   - verifies the staged inputs
   - installs the pinned apk packages and fails if apk resolves any other set
   - installs the Moby binaries and the agent to `/usr/local/bin`
   - checks that `wisp-agent --version` runs
   - copies the overlay and renders `/etc/wisp-release`
   - deletes man pages, docs, apk caches and logs, the staged inputs and WSL's generated `resolv.conf`, `hosts` and `hostname`
6. It terminates the distro and runs `wsl --export --format tar` into the build directory.
7. It rewrites the export as `dist/wisp-distro-<version>.tar.gz` (`xtask/src/distro/normalize.rs`):
   - It drops what WSL adds to every distro and the recipe does not contain: `/init` (an empty mount point for WSL's init), `/lost+found`, and the mount points below `/mnt` (`/mnt/<drive>`, `/mnt/wsl`, `/mnt/wslg`) and `/tmp` (`/tmp/.X11-unix`). `/mnt` and `/tmp` stay. WSL creates the rest again at import and boot, and an image for another VM backend (#80) must not carry them.
   - It sorts the entries by path and sets every timestamp to the commit time. The gzip header carries no name or time.
   - It keeps file contents, modes, owners, device numbers, hard and symbolic links and extended attributes.
8. It unregisters the build distro and deletes its directory. This also happens on errors and on Ctrl+C. A run killed hard (for example from Task Manager) can leave a `wisp-build-*` distro behind. The next run warns about it, and `wsl --unregister <name>` removes it.
9. It writes `dist/wisp-distro-<version>.manifest.txt` and prints the size and SHA256.

The tarball must stay at or below 120 MB (#22). The build fails if it is larger.

Only steps 3, 6 and 8 depend on WSL (`xtask/src/distro/wsl_builder.rs`). The input stream (`xtask/src/distro/stage.rs`) and `setup.sh` work in any x86_64 Alpine root, and the result is a plain rootfs tarball. Another backend (#75) can therefore reuse the recipe and swap only the import/export part.

## Reproducibility

Two builds of the same commit produce byte-identical tarballs, so their SHA256 matches. The manifest has one line per file in the tarball: path, type, mode, owner, size and SHA256 (or the symlink target). It leaves out timestamps, and it lists hard links as regular files, so it also compares tarballs from before the normalization.

Run the build twice to check it:

```powershell
cargo xtask build-distro
cargo xtask build-distro --verify-reproducible   # fails if the file list, any hash or the tarball's SHA256 differs
```

Without the flag, the build only reports whether the new manifest and tarball match the previous ones in the output directory.

`/etc/wisp-release` uses the commit date, not the build time. It is stable for the same commit and gets a `-dirty` suffix while the work tree has changes.

## Bumping versions

Change `versions.toml`, bump `distro.version` and build.

- **Moby:** pick the newest `docker-<ver>.tgz` from <https://download.docker.com/linux/static/stable/x86_64/>. Download it, compute `sha256sum`, and update `moby.version` and `moby.bundle`. Check that the bundle still contains every name in `moby.binaries`.
- **Alpine:** take the `alpine-minirootfs` entry for x86_64 from `https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/x86_64/latest-releases.yaml`. It gives the version, file name and sha256. Update `alpine.version`, `alpine.minirootfs` and the `v3.x` branch in `alpine.repositories`.
- **apk packages:** an Alpine release branch keeps only the newest build of each package. When Alpine ships a fix for a pinned package, the old version disappears from the mirror and the build stops, either with `apk add` unable to satisfy `name=version` or with a list of the differences. Update `[apk.packages]` and `[apk.dependencies]` to the versions it reports. You can also run `apk add` in a scratch `wisp-build-*` distro and copy the result of `apk info -v`.

  The pins cover the full closure on top of the minirootfs, so two builds from the same `versions.toml` either install identical packages or fail.
