# `wisp` distro recipe

The `wisp` WSL distro runs the Docker engine. Its contents are fixed by [ADR-010](../docs/adr/010-distro-image.md):

- Alpine minirootfs
- the upstream static Moby binaries
- a separate static crun binary and the Wisp containerd shim
- a few apk packages
- `wisp-agent` as the supervisor

There is no OpenRC and no systemd.

The default Docker runtime remains `runc`. Choose `--runtime crun` for the
alternate OCI runtime under containerd's standard shim, or `--runtime wisp`
for the Rust shim with runc. The [Fast profile](../docs/fast.md) additionally
registers `wisp-crun` for the Wisp shim with crun. The same executable is installed
as a separate file named `containerd-shim-wisp-crun-v2`. It selects crun by the
invoked name. Older prebuilt shim pairs use the shell wrapper. Compose accepts the
registered names under `runtime` on a service. Explicit user aliases take precedence. The Wisp
task executor uses the bundled binary at `/usr/local/bin/crun` directly.

`cargo xtask build-distro` turns this directory into `dist/wisp-distro-<version>.tar.gz`. It runs on a Windows machine with WSL2 and needs no Docker.

## Fast profile bundles

`cargo xtask build-distro --fast-profile` produces
an offline archive in `dist/fast/` or `dist/arm64/fast/`. Both Fast build
options select `release-agent-fast` for the agent and shim. This keeps the
release link settings and optimizes for speed. It may increase binary size.
The existing archive size limit still applies. An explicit `--agent`
uses the provided binaries without rebuilding them.

The x64 Fast build selects `rust-lld` and the static musl libraries of the
pinned Rust target for both Linux binaries. This keeps the [agent's resident
memory](../docs/benchmarks/2026-12-15-peer/README.md#agent-memory) bounded in
the sustained task experiment. The change is local to the build command.
Standard builds and ARM64 keep using `cargo zigbuild`. Both build paths
check the static executables before packaging.

The offline x64 bundle also contains a small, dynamically linked Rust
frontend at `/usr/local/libexec/wisp-fast/nft`. The build uses the musl
loader from the verified Alpine rootfs and checks its ELF interpreter.
The frontend loads the guest's own `libnftables.so.1`. The launcher
enables this path only for the private Fast dockerd with nftables when
the release advertises `WISP_FAST_NFT=1`. The standard CLI remains at
`/usr/sbin/nft`. The agent and OCI shim remain static.

On x64, `cargo xtask build-distro --fast-profile --fast-disk` also prepares a
128 GiB dynamic VHDX and a checksum pair for [`Start-WispFast -FastDisk`](../docs/fast.md#persistent-fast-disk).
The builder creates a new sparse file in its disposable guest, formats it
with ext4 fast commits, populates it from the normalized archive and checks
the filesystem. It converts the file to VHDX, compares the contents using
direct reads and verifies the copy back to Windows. Build-only tools are
[SHA256-pinned](../xtask/src/distro/fast_disk.sha256) and stay outside
the shipped filesystem. The VHDX is a separate local artifact. Filesystem
identifiers vary, so reproducibility checks cover the tarball and manifest.
Keep the corresponding `.tar.gz`, `.vhdx` and `.vhdx.sha256` files together.

The [fast profile](../docs/fast.md) starts offline. To include a userspace IPv4
helper for registry pulls and networked builds, use
`cargo xtask build-distro --fast-egress`. Its output
goes to `dist/fast-egress/` or `dist/arm64/fast-egress/`. An explicit `--out`
selects the exact target directory. The regular bundle omits this helper.
The extra `SLIRP4NETNS_VERSION` field in `/etc/wisp-release` distinguishes the
two images even when built from the same commit.

Select this bundle in `Start-WispFast` with `-Egress`. The WSL guest needs
`/dev/net/tun`. The agent starts [slirp4netns](https://github.com/rootless-containers/slirp4netns/blob/v1.3.8/slirp4netns.1.md)
under `/wisp/engine`. Only the helper opens outbound sockets in WSL's original
network. The TAP device, routes and firewall changes belong to the private
engine network. After the helper has entered its sandbox, the agent bind-mounts
a resolver pointing at `10.0.2.3` in its private mount namespace. The helper
uses the original WSL resolver. Reserve `10.0.2.0/24` for this link.

The helper disables host loopback forwarding, runs with its sandbox and
seccomp filter enabled, and exposes no forwarding API or incoming ports.
Outbound traffic can still reach addresses accessible from WSL, including
the LAN. The special short tasks keep their independent offline namespaces.
Failure to start or loss of the helper stops the profile. Closing the agent's
exit pipe asks the helper to stop. The agent reaps it before cgroup teardown.

## Layout

| Path | Purpose |
|---|---|
| `versions.toml` | Pinned Alpine minirootfs, Moby bundle, crun, optional slirp4netns, apk repositories and packages, and the distro version. |
| `arm64.toml` | ARM64 release URLs and SHA256 hashes for the minirootfs, Moby, crun and optional slirp4netns. |
| `setup.sh` | Runs as root inside the throwaway build distro. It installs packages and binaries, copies the overlay and strips the image. |
| `rootfs/` | Files copied verbatim into the image (mode 0644, owned by root). |
| `rootfs/etc/wsl.conf` | No systemd, automount with `metadata`, interop off, generated `resolv.conf`, root as the default user. |
| `rootfs/etc/docker/daemon.json` | The default dockerd config: overlay2, `local` log driver with size limits, containerd snapshotter off. `wisp-agent serve` overwrites it at each engine start with its defaults, the user's `docker.daemon` overrides and the keys it manages (`hosts`, `containerd`, `cgroup-parent`, the cgroup driver); see [docs/agent-protocol.md](../docs/agent-protocol.md). |
| `rootfs/etc/wisp-release` | Template for distro, Alpine, Moby, crun and agent versions, commit, date, profile support and the staged payload digest. |

## What the build does

1. It downloads the minirootfs, Moby bundle and crun into the architecture's download cache under `.cache/` and checks each SHA256. A cached file is reused while its hash matches. The build rejects a crun binary with an ELF interpreter or the wrong architecture.
2. The standard x64 build cross-compiles `wisp-agent` on the host for `x86_64-unknown-linux-musl` with `cargo zigbuild --profile release-agent`. This is the option ADR-008 leaves open. See [Fast profile bundles](#fast-profile-bundles) for the experimental build. `--agent <path>` uses a prebuilt binary instead. If `zig` is not on `PATH`, xtask asks Python for the binary of the `ziglang` pip package.
3. It imports the minirootfs as `wisp-build-<random>` with `wsl --import --version 2`. The install directory is under `.cache/build/`.
4. It streams `setup.sh`, a generated `build.env`, `inputs.sha256`, the Moby bundle, crun, the agent and its shim, and `rootfs/` into the distro as a tar on stdin. Nothing is read through `/mnt/<drive>`, so the build does not depend on WSL drive automounting or on the drive the repo lives on.
5. It runs `setup.sh`, which:
   - verifies the staged inputs
   - installs the pinned apk packages and fails if apk resolves any other set
   - installs the Moby binaries, crun, agent and shim to `/usr/local/bin`
   - checks crun's seccomp support and the agent and shim versions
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

`WISP_FAST_PROFILE=1` advertises support for the private Fast launch. The
`PAYLOAD_SHA256` field identifies the staged inputs and rootfs overlay so
two local builds of a dirty checkout can be distinguished. The Fast installer
checks release metadata before making a change. The digest is an identifier.
Keep verifying the selected archive against a trusted source.

## Bumping versions

Change `versions.toml`, bump `distro.version` and build.

- **slirp4netns** uses the upstream [static release assets](https://github.com/rootless-containers/slirp4netns/releases/tag/v1.3.8). Pin `slirp4netns-x86_64` and `slirp4netns-aarch64` from the same release and record the SHA256 for each architecture. Update the [tagged source](https://github.com/rootless-containers/slirp4netns/tree/v1.3.8) and [GPL-2.0-or-later license text](https://github.com/rootless-containers/slirp4netns/blob/v1.3.8/COPYING) in `installer/third-party.toml`. When the helper is present, the build checks its architecture, static linking, staged SHA256 and seccomp support. Packaging checks the binary against the selected architecture's pin and includes its notice.
- **crun** uses the upstream [static release assets](https://github.com/containers/crun/releases). Pin the matching `linux-amd64-disable-systemd` and `linux-arm64-disable-systemd` URLs and SHA256 digests in `versions.toml` and `arm64.toml`. Update the source archive and both license pins in `installer/third-party.toml`. Packaging checks crun's bytes against the target's pin even for a prebuilt distro.
- **Moby:** pick the newest `docker-<ver>.tgz` from <https://download.docker.com/linux/static/stable/x86_64/>. Download it, compute `sha256sum`, and update `moby.version` and `moby.bundle`. Check that the bundle still contains every name in `moby.binaries`.
- **Alpine:** take the `alpine-minirootfs` entry for x86_64 from `https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/x86_64/latest-releases.yaml`. It gives the version, file name and sha256. Update `alpine.version`, `alpine.minirootfs` and the `v3.x` branch in `alpine.repositories`.
- **apk packages:** an Alpine release branch keeps only the newest build of each package. When Alpine ships a fix for a pinned package, the old version disappears from the mirror and the build stops, either with `apk add` unable to satisfy `name=version` or with a list of the differences. Update `[apk.packages]` and `[apk.dependencies]` to the versions it reports. You can also run `apk add` in a scratch `wisp-build-*` distro and copy the result of `apk info -v`.

  The pins cover the full closure on top of the minirootfs, so two builds from the same `versions.toml` either install identical packages or fail.
