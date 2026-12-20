# Wisp 0.3.1 vs Docker Desktop 4.26.1

The same Windows 11 PC ran a three-service Compose project and a build that wrote a 1 GiB random layer. With Compose active, the Windows process trees used **13.7 MiB for Wisp** and **260.0 MiB for Docker Desktop** at the median. The build took **58.9 s** and **103.0 s** respectively.

[All recorded windows and timings](docker-desktop.csv) · [Wisp version and storage measurements](README.md) · [Original Docker Desktop report](../../benchmarks.md#docker-desktop)

| Session | Date | Engine | Runs |
|---|---|---|---:|
| Wisp 0.3.1, standard profile | 20 December 2026 | 29.10.2 | 3 |
| Docker Desktop 4.26.1, build 131620 | 12 December 2026 | 24.0.7 | 3 |

We reused the saved Docker Desktop measurements. The two products ran in separate sessions, eight days apart. Each run number gives the order within that product’s session. The version, engine, application data, background activity and cache state can all affect these results.

## Windows memory

The sampler collected the private working set of each product’s Windows processes once per second with the app window closed. Each number is the median of three run medians in MiB. The change column compares Wisp with Docker Desktop, using unrounded values.

![Median Windows private working set in MiB, excluding the WSL virtual machine. Both engines ran at idle. Idle · Wisp 13.4 MiB, Docker Desktop 235.7 MiB. Compose · Wisp 13.7 MiB, Docker Desktop 260.0 MiB. During build · Wisp 17.5 MiB, Docker Desktop 248.2 MiB. After build · Wisp 13.6 MiB, Docker Desktop 257.5 MiB.](../../../website/benchmark-v0.3.1-memory.svg)

| Workload | Wisp (MiB) | Docker Desktop (MiB) | Difference for Wisp |
|---|---:|---:|---:|
| Idle, both engines running | 13.4 | 235.7 | 94.3% less |
| Compose project | 13.7 | 260.0 | 94.7% less |
| During build | 17.5 | 248.2 | 92.9% less |
| Last minute of five after build | 13.6 | 257.5 | 94.7% less |

**WSL memory is excluded.** These figures describe the Windows overhead. They do not measure total RAM consumption or the memory of the Linux engine and containers. The shared `vmmemWSL` process also includes other workloads. We could not isolate Docker Desktop’s Linux memory from that total.

- **Idle with both engines running.** For Wisp, the sampler took the last 60 seconds of a five-minute wait with no containers. Docker Desktop’s idle window lasted 60 seconds after a five-second pause. Wisp’s Linux engine used 133.7 MiB in its own control group during the five-minute test.
- **Idle with the Wisp engine stopped.** In a separate 60-second window, Wisp’s daemon stayed resident with the engine and its distribution stopped. Its median was **6.4 MiB**. Docker Desktop’s engine stayed running, so the chart uses the running-engine comparison.
- **Compose.** PostgreSQL, Redis and Node.js ran for ten minutes. The app tried to connect to the database and cache once per second. We skipped the first 30 seconds. At the end, `docker stats` reported 79.6 MiB and 80.0 MiB across the three containers at the median. The Windows chart excludes both of those values.
- **After the build.** We sampled the final minute of a five-minute wait. Wisp’s idle timeout was set to five minutes for this scenario. The median time until the test distribution stopped was 302.1 s after the timer was enabled.

The Wisp process tree includes `wispd.exe` and the Windows helpers it started. The Desktop sampler tracked the app, backend, helper processes and their descendants. It could not read `docker-scout.exe` in at least one sample.

### Wisp memory inside WSL

The Wisp dashboard measures the Linux engine separately from the Windows processes shown above. The engine’s control group includes containers and file cache. For example, during Compose it held **459.3 MiB** at the median. The **79.6 MiB** reported by `docker stats` at the end of the run covers the containers within that group. Adding the two would double count memory.

| Workload | Wisp engine including cache (MiB) |
|---|---:|
| Idle, engine running | 133.7 |
| Compose project | 459.3 |
| During build | 1,440.3 |
| Last minute of five after build | 115.5 |

These are medians of the same three sampling windows per workload as the Windows chart. The engine is only part of the Linux distribution. We have no equivalent control group readings for Docker Desktop.

## Build time

The benchmark timed the Windows Docker CLI from launch to build completion with a local `alpine:3.20` base. One step generated 1,073,741,824 bytes from `/dev/urandom` and computed SHA-256. A second step ran `gzip -1` and counted the compressed bytes. Each run changed the instruction marker to prevent reuse of those two steps. The build did not download the base image during timing.

![Median time to build a 1 GiB random layer and compress it with gzip. Wisp 0.3.1 took 58.9 s and Docker Desktop 4.26.1 took 103.0 s. Wisp took 42.8% less time at the median.](../../../website/benchmark-v0.3.1-build.svg)

| Product | Run 1 (s) | Run 2 (s) | Run 3 (s) | Median (s) |
|---|---:|---:|---:|---:|
| Wisp 0.3.1 | 57.2 | 58.9 | 59.2 | **58.9** |
| Docker Desktop 4.26.1 | 107.0 | 101.8 | 103.0 | **103.0** |

Wisp took 42.8% less time at the median. With three builds per version, the figures describe this workload and setup only. A build dominated by dependency downloads or cached layers can behave differently.

## Windows CPU

Each run reports CPU time as a percentage of all 12 logical processors over the window. The table shows medians across the three runs. A reading of 0.000% means the sampler detected no CPU use at this precision. These percentages exclude the Linux VM. They have a different denominator from the [idle Linux readings](README.md#why-an-idle-engine-still-uses-memory), which use one CPU core.

| Workload | Wisp | Docker Desktop |
|---|---:|---:|
| Idle | 0.000% | 0.046% |
| Compose | 0.001% | 0.543% |
| During build | 0.002% | 0.251% |
| After build | 0.000% | 0.048% |

## Test environment and source data

- AMD Ryzen 5 3600, 32 GiB RAM, Windows 11 Pro build 26300, WSL 3.0.5.0. Both sessions used the same [scenario definitions](https://github.com/arellak/Wisp/blob/v0.3.1/xtask/src/bench/workload.rs), [Windows sampling method](https://github.com/arellak/Wisp/blob/v0.3.1/xtask/src/bench/sampler.rs) and [aggregation method](https://github.com/arellak/Wisp/blob/v0.3.1/xtask/src/bench/stats.rs).
- Docker Desktop used its existing data disk with Resource Saver enabled and a configured 2 GiB limit. The earlier report did not record the four image digests. The same image tags may resolve to different content on different dates.
- The [Wisp 0.3.1 release](https://github.com/arellak/Wisp/releases/tag/v0.3.1) binaries were checked against the published software inventory. The temporary test engine used a fresh distribution, a 2 GiB limit, private pipes and a separate Docker configuration. Its launcher gave the packaged Linux agent a private network namespace. The test runner preloaded images before timing and omitted unrelated GUI and startup scenarios. Idle shutdown was disabled outside the post-build wait. After each automatic stop, the runner started the engine again and checked that the built image was at least 1 GiB before removing it.
- The [CSV](docker-desktop.csv) contains one row per scenario per run. Empty fields denote measurements that do not apply or were unavailable. The `host_private_mib` column is the median of the one-second samples. The `engine_mib` column covers the Wisp engine control group including cache. The `container_stats_mib` readings come from the end of each Compose run and overlap with the engine figures. Each `build_seconds` entry is one end-to-end timing. The CSV retains the original precision.

### Wisp image manifests

The Wisp run used these Linux x64 manifests. Every layer and configuration blob was checked against its SHA-256 digest before loading.

| Image | Manifest digest |
|---|---|
| `postgres:16-alpine` | `sha256:a21b89cba8b1d2fde2c32d6bf5b50d540ab370ac05e93dfc63ad36a8893341ae` |
| `redis:7-alpine` | `sha256:e4ee3e03ce8f75471f40937a7c6b2b0e500390b6812fcdf5cb32c01295ded446` |
| `node:22-alpine` | `sha256:b68355f52e69a1401b0dfa53f8655f4fe906cf92729e6a5a4b25966de109c975` |
| `alpine:3.20` | `sha256:c64c687cbea9300178b30c95835354e34c4e4febc4badfe27102879de0483b5e` |
