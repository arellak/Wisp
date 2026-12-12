# Wisp

Wisp is a lightweight replacement for Docker Desktop on Windows, written in Rust. A later opt-in HCS backend adds a small Go helper built on Microsoft's `hcsshim` ([ADR-015](docs/adr/015-implementation-language.md)).

Docker Desktop keeps an Electron GUI, several backend processes and its VM running all the time. Wisp keeps only a tiny daemon and a tray icon. It starts the Docker engine when you use Docker, and stops it again when you don't. The engine itself is upstream Moby (`dockerd`, `containerd`, `runc`) in a dedicated WSL2 distro, so `docker`, `docker compose` and every tool that speaks the Docker API work unchanged.

The roadmap and all planned work live in GitHub issues: start at [#1](https://github.com/arellak/Wisp/issues/1).

## User guide

- [Getting started](docs/guide/getting-started.md): requirements, install, first run, the `wisp` docker context, the tray and the app
- [Switching from Docker Desktop](docs/guide/switching-from-docker-desktop.md): `wisp migrate`, credentials, contexts and running both side by side
- [FAQ](docs/guide/faq.md): memory and idle stop, disk, bind mounts, ports, `host.docker.internal`, `.wslconfig`, autostart
- [Troubleshooting](docs/guide/troubleshooting.md): every `wisp doctor` check and the diagnostics bundle
- [Configuration reference](docs/config.md)

## Budgets

| State | Target |
|---|---|
| wispd idle, engine stopped | ≤ 15 MB, ~0% CPU, 0 MB VM memory |
| Engine running, 0 containers | ≤ 200 MB in the WSL VM |
| GUI open / closed | ≤ 60 MB / 0 MB |
| Warm / cold start to the first `docker ps` | ≤ 1.5 s / ≤ 4 s |

Measured numbers, the method and the comparison with Docker Desktop are in [docs/benchmarks.md](docs/benchmarks.md) (`cargo xtask bench`). In short: idle, Wisp's host processes use 6.5 MiB and nothing runs in the VM, where Docker Desktop's use 236 MiB and its engine keeps running. A small compose stack grows the WSL VM by 136 MiB with Wisp, engine start included, and by 705 MiB with Docker Desktop. The warm start (2.9 s) still misses its 1.5 s budget ([#158](https://github.com/arellak/Wisp/issues/158)).

## Architecture

```
crates/
  wisp-core/        config (TOML), paths, errors, tracing/log setup, shared types
  wisp-ipc/         control protocol + named-pipe client/server (wispd <-> GUI/CLI)
  wisp-platform/    platform traits; `wsl` backend, later `macos`
  wisp-engine/      Docker API relay, Windows path translation, host.docker.internal, docker contexts
  wispd/            per-user host daemon: engine supervisor, \\.\pipe\wisp_engine, \\.\pipe\wisp, tray icon
  wisp-cli/         `wisp`: start/stop/status/logs/doctor/disk/migrate/config
  wisp-gui/         Slint app, started on demand
  wisp-agent/       musl binary inside the distro: supervises containerd + dockerd
  wisp-migrate/     Docker Desktop detection and import
xtask/              cargo xtask: check, build-distro, fetch-cli, bench, dist, roadmap-sync
distro/             rootfs recipe for the `wisp` WSL distro
installer/          MSI sources
docs/               ARCHITECTURE.md, adr/, research/, guide/
```

```
docker.exe / docker compose / IDEs ──▶ \\.\pipe\wisp_engine ──────────────┐
wisp-gui (Slint, on demand) ──┬── bollard ───────────────────────────────┤
                              └── wisp-ipc ──▶ \\.\pipe\wisp ─┐           │
wisp CLI ──────────────────────── wisp-ipc ───────────────────┤           │
                                                              ▼           ▼
                 wispd (tray · engine supervisor · relay with path rewrite · idle timer · metrics)
                                                              │
                                                              ▼
        WSL2 VM ─ distro "wisp": wisp-agent ─▶ containerd + dockerd ─▶ containers
```

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and the [ADRs](docs/adr/README.md).

## Development

Prerequisites:

- Windows 10 22H2+ or Windows 11 with WSL2 (`wsl --install --no-distribution`)
- Rust via [rustup](https://rustup.rs). The toolchain is pinned in `rust-toolchain.toml` and installs itself.
- Zig for cross-building `wisp-agent` to Linux musl: `pip install ziglang` (or a Zig on `PATH`), plus `cargo install cargo-zigbuild`
- `cargo install cargo-deny` for the license and advisory check

Build and check:

```powershell
cargo build --workspace
cargo xtask check          # fmt, clippy (also compiles .slint files), tests, cargo-deny
cargo xtask check --fast   # fmt + clippy only
cargo xtask check -j 4     # limit build parallelism
```

Build the `wisp` WSL distro (needs WSL2 and network access, no Docker):

```powershell
cargo xtask build-distro                        # -> dist\wisp-distro-<version>.tar.gz + .manifest.txt
cargo xtask build-distro --agent <path>         # use a prebuilt musl wisp-agent instead of cross-building it
cargo xtask build-distro --verify-reproducible  # fail if the result differs from the previous manifest
```

The build imports a throwaway `wisp-build-<random>` distro and always unregisters it again. The recipe, the pinned versions and how to bump them are described in [distro/README.md](distro/README.md).

Fetch the Windows docker CLI bundle pinned in [cli/versions.toml](cli/versions.toml):

```powershell
cargo xtask fetch-cli   # -> dist\bin\docker.exe, docker-credential-wincred.exe; dist\cli-plugins\docker-compose.exe, docker-buildx.exe
```

It checks every download against its SHA256 and then runs each binary with a throwaway `DOCKER_CONFIG`, never your own `%USERPROFILE%\.docker`.

Build the per-user installer (needs a .NET runtime 6 or later for the pinned WiX Toolset, and the distro tarball from `build-distro`):

```powershell
cargo xtask package -j 4   # -> dist\Wisp-<version>-x64.msi, validated without installing it
```

What the MSI installs, how to verify the unsigned download and the manual test plan are in [docs/install.md](docs/install.md).

Contributing rules are in [CONTRIBUTING.md](CONTRIBUTING.md); agent rules in [AGENTS.md](AGENTS.md).

## License

Wisp is licensed under the [GNU General Public License v3.0 or later](LICENSE), with one additional term under section 7(b): distributed copies and forks must keep the attribution "Based on Wisp by arellak (https://github.com/arellak/Wisp)" visible in their About screen or version output. See [NOTICE](NOTICE). Bundled third-party components keep their own licenses.
