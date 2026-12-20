# Wisp

[![Discord](https://img.shields.io/discord/1581506880310616159?logo=discord&logoColor=white&label=Discord&color=5865F2)](https://discord.gg/tUw4KZMWrq)
[![GitHub stars](https://img.shields.io/github/stars/arellak/Wisp?logo=github&label=Stars)](https://github.com/arellak/Wisp/stargazers)
[![Downloads](https://img.shields.io/github/downloads/arellak/Wisp/total?logo=windows&label=Downloads)](https://github.com/arellak/Wisp/releases)
[![Views](https://visitor-badge.laobi.icu/badge?page_id=arellak.Wisp&left_text=Views)](https://github.com/arellak/Wisp)
[![Commit activity](https://img.shields.io/github/commit-activity/m/arellak/Wisp?label=Commits)](https://github.com/arellak/Wisp/commits/main)
[![Open issues](https://img.shields.io/github/issues/arellak/Wisp?label=Issues)](https://github.com/arellak/Wisp/issues)
[![License](https://img.shields.io/github/license/arellak/Wisp?label=License)](LICENSE)

> [!WARNING]
> **Wisp v0.3.1 is still unstable.**
> Development builds may break, change settings or cause data loss. Use a disposable test environment and keep production workloads elsewhere.
>
> Back up important data before testing. Keep your original engine and its data until you have verified the copy and tested a restore.

Wisp is an independent, open-source alternative to Docker Desktop for Windows x64, written in Rust. It runs the Moby engine in a dedicated WSL 2 distribution. A small tray daemon starts the engine on demand and can stop it when idle. Use the Docker CLI, Compose or Wisp’s desktop app to manage containers.

**Project status** · [Website](https://wisp-stack.org/) · [Roadmap](https://github.com/arellak/Wisp/issues/1) · [Known issues](https://github.com/arellak/Wisp/issues) · [Releases](https://github.com/arellak/Wisp/releases) · [Security policy](SECURITY.md) · [License](#license)

**[Download Wisp v0.3.1 for Windows x64](https://github.com/arellak/Wisp/releases/download/v0.3.1/Wisp-0.3.1-x64.msi)** · [SHA-256](https://github.com/arellak/Wisp/releases/download/v0.3.1/Wisp-0.3.1-x64.msi.sha256) · [Release notes](https://github.com/arellak/Wisp/releases/tag/v0.3.1) · [Installation and verification](docs/install.md#download-and-verify)

This installer is **unsigned** and requires manual updates. The [release security review](https://github.com/arellak/Wisp/issues/77) is still open. The Start menu opens standard Wisp. The [experimental performance profile](docs/fast.md#start-the-installed-profile) is optional and has separate storage.

## User guide

**Performance reporting is on by default.** Builds with a configured receiver share coarse hardware and Wisp performance measurements. Opt out in setup, in Settings → General → Privacy or with `wisp config set general.telemetry false`. See [what is sent and retained](docs/telemetry.md).

- [Getting started](docs/guide/getting-started.md): requirements, install, first run, the `wisp` docker context, the tray and the app
- [Switching from Docker Desktop](docs/guide/switching-from-docker-desktop.md): `wisp migrate`, credentials, contexts and running both side by side
- [FAQ](docs/guide/faq.md): memory and idle stop, disk, bind mounts, ports, `host.docker.internal`, `.wslconfig`, autostart
- [Troubleshooting](docs/guide/troubleshooting.md): every `wisp doctor` check and the diagnostics bundle
- [Configuration reference](docs/config.md)

## Wisp 0.3.1 benchmarks

With two Compose services and five Windows bind mounts, median engine stop time dropped from **4.73 s to 164 ms**. The first `docker ps -aq` after shutdown still took about **1.3 s**. These are three trials per version on one Windows 11 PC with WSL 2 on 20 December 2026. All three 0.3.0 runs completed the timings but failed the subsequent watch checks.

[![Standard Wisp, three trials per version. Engine stop went from 4725.06 to 164.15 ms (96.5% shorter). Compose up went from 2881.46 to 932.90 ms (67.6% shorter). Compose stop went from 511.61 to 450.09 ms (12.0% shorter). First docker ps -aq went from 1256.90 to 1297.48 ms (3.2% longer).](website/benchmark-v0.3.1.svg)](docs/benchmarks/2026-12-20/README.md)

In a separate 110-second trial per version, 0.3.0 ran out of file descriptors and Compose stop timed out at 25 s. Wisp 0.3.1 stopped both services in **550 ms**. After restart in the shorter trials, the idle Linux engine used **198.04 MiB** including cache, or **49.14 MiB** excluding inactive file cache. Median CPU use was **0.152% of one core**.

The optional profile also ran five operations on persistent USB and NVMe storage. All five medians remained above 100 ms on both drives. The storage comparison used the same 0.3.1 package throughout.

[Method and raw data](docs/benchmarks/2026-12-20/README.md) · [Interactive results to open locally](docs/benchmarks/2026-12-20/index.html) · [Benchmark history](docs/benchmarks.md)

## Wisp vs Docker Desktop

With **both engines running** and no containers active, Wisp 0.3.1 used **13.4 MiB** of Windows process memory and Docker Desktop 4.26.1 used **235.7 MiB**. With the three-service Compose project running, the medians were **13.7 MiB** and **260.0 MiB**. These figures exclude the WSL virtual machine.

Inside WSL, the Wisp engine used [459.3 MiB during Compose](docs/benchmarks/2026-12-20/docker-desktop.md#wisp-memory-inside-wsl) including containers and cache. The shared VM prevented a comparable Linux reading for Docker Desktop.

[![Median Windows private working set in MiB, excluding the WSL virtual machine. Both engines ran at idle. Idle · Wisp 13.4 MiB, Docker Desktop 235.7 MiB. Compose · Wisp 13.7 MiB, Docker Desktop 260.0 MiB. During build · Wisp 17.5 MiB, Docker Desktop 248.2 MiB. After build · Wisp 13.6 MiB, Docker Desktop 257.5 MiB.](website/benchmark-v0.3.1-memory.svg)](website/benchmark-v0.3.1-memory.svg)

The image build created a 1 GiB random layer, computed SHA-256 and ran gzip. Median time was **58.9 s** for Wisp and **103.0 s** for Docker Desktop.

[![Median time to build a 1 GiB random layer and compress it with gzip. Wisp 0.3.1 took 58.9 s and Docker Desktop 4.26.1 took 103.0 s. Wisp took 42.8% less time at the median.](website/benchmark-v0.3.1-build.svg)](website/benchmark-v0.3.1-build.svg)

Each product ran three times on the same Windows 11 PC. We measured Wisp on **20 December 2026** and reused the saved Docker Desktop measurements from **12 December 2026**. The two sessions used different engine versions, storage and cache states. With its engine stopped, Wisp’s daemon used 6.4 MiB in a separate idle measurement.

[Procedure and caveats](docs/benchmarks/2026-12-20/docker-desktop.md) · [All runs](docs/benchmarks/2026-12-20/docker-desktop.csv) · [Earlier chart from 12 December](website/benchmark-comparison.svg)

## Performance targets

| State | Target |
|---|---|
| wispd idle, engine stopped | ≤ 15 MB, ~0% CPU, 0 MB VM memory |
| Engine running, 0 containers | ≤ 200 MB in the WSL VM |
| GUI open / closed | ≤ 60 MB / 0 MB |
| Warm / cold start to the first `docker ps` | ≤ 3 s / ≤ 6 s ([amended](docs/adr/009-resource-budget.md#amendment-2026-12-12-start-targets) from 1.5 s / 4 s) |

In the [earlier measurements](docs/benchmarks.md#results-against-the-adr-009-budgets), the idle daemon used 6.5 MiB with the engine stopped. The median was [2.80 s for a warm start](https://github.com/arellak/Wisp/issues/158) and [5.33 s for a cold start](https://github.com/arellak/Wisp/issues/168), within the amended targets; the original 1.5 s and 4 s were not reached. Results depend on the machine and other WSL workloads.

## Architecture

```
crates/
  wisp-core/        config (TOML), paths, errors, tracing/log setup, shared types
  wisp-ipc/         control protocol + named-pipe client/server (wispd <-> GUI/CLI)
  wisp-platform/    platform traits; `wsl` backend, later `macos`
  wisp-engine/      Docker API relay, Windows path translation, host.docker.internal, docker contexts
  wispd/            per-user engine supervisor, Docker relay, control pipe and tray icon
  wisp-cli/         `wisp`: start/stop/status/logs/doctor/disk/migrate/config
  wisp-gui/         Slint app, started on demand
  wisp-agent/       musl binary inside the distro: supervises containerd + dockerd
  wisp-migrate/     Docker Desktop detection and import
xtask/              cargo xtask tasks including check, build-distro, fetch-cli, bench and package
distro/             rootfs recipe for the `wisp` WSL distro
installer/          MSI sources
docs/               ARCHITECTURE.md, adr/, research/, guide/
```

```
docker.exe / docker compose / IDEs ──▶ \\.\pipe\wisp_engine ──────────────┐
wisp-gui (Slint, on demand) ──┬── bollard ───────────────────────────────┤
                              └── wisp-ipc ──▶ per-user pipe ┐           │
wisp CLI ──────────────────────── wisp-ipc ───────────────────┤           │
                                                              ▼           ▼
                 wispd (tray · engine supervisor · relay with path rewrite · idle timer · metrics)
                                                              │
                                                              ▼
        WSL2 VM ─ distro "wisp": wisp-agent ─▶ containerd + dockerd ─▶ containers
```

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and the [ADRs](docs/adr/README.md).

## Development

The [experimental WSL profile](docs/fast.md) keeps a Windows client running between commands and uses its own distro, data and endpoints. Its built-in Linux agent runs short isolated tasks offline by default. A task can opt into [one private TCP service](docs/fast.md#one-private-tcp-peer). The [persistent Fast disk](docs/fast.md#persistent-fast-disk) is an optional x64 setup. The [installer with Fast](docs/fast.md#start-the-installed-profile) keeps the standard Wisp shortcut. Start Fast from PowerShell.

The [16 December comparison](docs/benchmarks/2026-12-16-fast/README.md) measures networking, complete container lifecycles and uncached builds on two persistent Fast versions. Open the [interactive timings](docs/benchmarks/2026-12-16-fast/index.html) locally to explore all 144 workloads. See the [three-version comparison](docs/benchmarks/2026-12-15-three-way/README.md) for stock Wisp and the older Wisp shim, and the [recovery checks](docs/benchmarks/2026-12-15-recheck/README.md) for persistence.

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
cargo xtask package -j 4 --allow-placeholder-key
```

This creates a development MSI in `dist/`. The repository currently ships a placeholder update key. Builds made with that key cannot update themselves. See the [installer and release instructions](docs/install.md) for validation, signing and manual checks.

## Community

[Join the Wisp Discord server](https://discord.gg/tUw4KZMWrq) to ask questions and follow releases.

## Contributing and reporting problems

Read [CONTRIBUTING.md](CONTRIBUTING.md) before starting work. For ordinary bugs, [search existing issues](https://github.com/arellak/Wisp/issues) and include the version, platform, reproduction steps and expected and actual results. Remove secrets and personal information from examples and logs.

Report suspected vulnerabilities [privately on GitHub](https://github.com/arellak/Wisp/security/advisories/new). See [SECURITY.md](SECURITY.md) for what to include.

## License

Copyright © 2026 arellak. Wisp is licensed under the [GNU General Public License, version 3 or later](LICENSE) (`GPL-3.0-or-later`), with the attribution requirement in [NOTICE](NOTICE) under section 7(b). Wisp is provided **without warranty** to the extent permitted by applicable law. See sections 15 and 16 of the license.

When distributing Wisp or a modified version, preserve the attribution below in the places specified by [NOTICE](NOTICE).

> Based on Wisp by arellak (https://github.com/arellak/Wisp)

Bundled third-party software retains its own licenses. Packaging generates `THIRD_PARTY_NOTICES.md` alongside the license and attribution notice. Wisp is an independent project and is not affiliated with or endorsed by Docker, Inc.
