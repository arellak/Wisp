# Benchmarks: Wisp vs Docker Desktop

Measured with `cargo xtask bench` ([#42](https://github.com/arellak/Wisp/issues/42)) against the budgets of [ADR-009](adr/009-resource-budget.md). MiB is 2^20 bytes; ADR-009's "MB" budgets are compared as written (1 MB = 10^6 bytes), so 200 MB is 190.7 MiB.

Status (2026-12-12): Wisp is measured, three runs per scenario. The engine-running row was measured again after the start-up reclaim of [#157](https://github.com/arellak/Wisp/issues/157) (`--scenario engine-idle`); the other rows are from the first run ([#42](https://github.com/arellak/Wisp/issues/42)). Docker Desktop was measured later the same day, after the owner restarted it, with `cargo xtask bench --target docker-desktop` (three runs; see [Docker Desktop](#docker-desktop)). Both products ran on the same machine, but not at the same time. The warm start was split into phases and measured before and after [#158](https://github.com/arellak/Wisp/issues/158)'s changes with the warm-start test, not the benchmark ([Warm start phases](#warm-start-phases)).

## Results against the ADR-009 budgets

Medians of three runs. ✅ within budget, ❌ missed, – not measured.

| ADR-009 state | Budget | Wisp (measured) | | Docker Desktop |
|---|---|---|---|---|
| wispd idle, engine stopped | ≤ 15 MB private WS, ~0 % CPU, 0 MB VM memory | `wispd.exe` 6.5 MiB (6.8 MB), 0.00 % CPU; distro stopped, so 0 MB in the VM | ✅ | host processes 235.7 MiB, 0.05 % CPU; its engine keeps running in the VM (`vmmemWSL` 1068 MiB) |
| Engine running, 0 containers, after 5 min | ≤ 200 MB in the VM attributable to the distro | engine cgroup 160.0 MiB (168 MB), whole distro cgroup 202.4 MiB (212 MB); `vmmemWSL` delta 176.8 MiB (185 MB). Host side 13.3 MiB (`wispd` 6.8 + the agent's `wsl.exe`, `conhost.exe`, `wslhost.exe` 6.4). Before #157: engine 235.9 MiB (247 MB) | ✅ | same as the idle row: its engine never stops |
| GUI window open / closed | ≤ 60 MB / 0 MB | `wisp-gui.exe` 11.2 MiB (11.7 MB), 0.02 % CPU; after it exits, 0 | ✅ | not measured |
| `wisp` CLI | short-lived, ≤ 10 MB | `wisp status --json`: peak working set 8.1 MiB (8.5 MB), private working set at most 0.9 MiB | ✅ | n/a |
| Cold start (VM not running) → `docker ps` | ≤ 4 s | 5.55 s (runs: 5.55, 5.60, 4.78 s; measured by hand after `wsl --shutdown` with the owner's approval, see [Caveats](#caveats)), [#168](https://github.com/arellak/Wisp/issues/168) | ❌ | not measured: the benchmark never restarts Docker Desktop |
| Warm start (VM up, distro stopped) → `docker ps` | ≤ 1.5 s | 2.80 s with the benchmark after [#158](https://github.com/arellak/Wisp/issues/158)'s changes (runs: 2.83, 2.80, 2.78 s, measured 2026-12-12); 2.94 s before them (runs: 2.86, 2.94, 3.02 s; single starts 2.78–3.88 s). An empty engine in its own network namespace: 2.19 s before [#158](https://github.com/arellak/Wisp/issues/158)'s changes, 2.09 s after ([Warm start phases](#warm-start-phases)); 2.02 s with iptables and 1.53 s with the opt-in nftables firewall backend ([#191](https://github.com/arellak/Wisp/issues/191), [Warm start per firewall backend](#warm-start-per-firewall-backend)) | ❌ | n/a |
| Idle shutdown after the last container stops | default 5 min | the distro stopped 303 s after the last API call in all three runs | ✅ | – |

The first start, which imports the distro from the bundled tarball, took 8.0 s.

### Notes on the misses

- **Engine at idle** (fixed by [#157](https://github.com/arellak/Wisp/issues/157)). Before #157 the engine cgroup sat at 140 MiB in run 1 and 236 MiB in runs 2 and 3, because the `gentle` reclaim ([ADR-012](adr/012-resource-limits-and-reclaim.md)) ran only after a pull, build, load or prune. `memory.stat` of `/wisp` in a `wisp-test-*` engine 6 s and 40 s after the start (no change in between):

  | Part | MiB |
  |---|---|
  | `anon`: dockerd 16.4, containerd 9.8, wisp-agent 0.5 (RSS anonymous) | 26 |
  | `file_mapped`: the parts of the dockerd (97 MiB) and containerd (38 MiB) binaries in use | 92 |
  | unmapped page cache, most likely readahead of the same binaries (not measured per file) | 114 |
  | kernel (stacks, page tables, slab) | 2 |
  | total `memory.current` | 237 |

  `light` then kept 64 MiB and skipped requests under 128 MiB, so it would not have freed the 114 MiB even when asked. #157 adds a reclaim 60 s after the engine is ready and lowers `light` to keep 32 MiB and skip less than 32 MiB. Written by hand, reclaiming the 114 MiB took the engine to 128 MiB, and `docker ps` stayed at 150–190 ms before and after. With the change, the engine-idle runs give 128, 160 and 164 MiB (median 160 MiB = 168 MB). The whole distro cgroup (202 MiB median) also holds WSL's own `init` and `plan9` processes, which Wisp does not control. The `vmmemWSL` delta (run deltas −53, 248 and 177 MiB) shares the VM with Docker Desktop and other agents' builds and stays noisy.

  Not applied: Go GC tuning (`GOGC`, `GOMEMLIMIT`) for dockerd and containerd could only shrink their 26 MiB of anonymous memory, a few MiB at best (estimated, not measured). The 92 MiB of mapped binary code stays as long as the engine runs.
- **Warm start.** Already tracked in [#36](https://github.com/arellak/Wisp/issues/36), which measured 2.1–2.9 s with the iptables firewall backend. [Warm start phases](#warm-start-phases) splits it up.

## Warm start phases

Measured for [#158](https://github.com/arellak/Wisp/issues/158) on 2026-12-12 with `crates/wispd/tests/warm_start_wsl.rs` (release build, `WISP_TEST_WARM_RUNS=5`): a disposable `wisp-test-warm-*` engine without containers or images, whose agent runs in its own network namespace (`unshare -n`), so dockerd's firewall rules never reach the shared one. Each start: `wisp stop`, 1 s pause (the VM stays up), then `docker ps` against wispd's pipe. Before and after alternated, three runs of five starts each. Other agents' `cargo` builds ran on the machine at the same time, so single starts vary by ±0.2 s.

wispd now logs one line per start with the phases, counted from the start (the agent reports its part in `ready`), and one line when the first answer reaches the client whose request started the engine:

```text
engine started in 2041 ms (launched 109, agent connected 745, containerd spawned 747, containerd ready 960, dockerd ready 2024, agent ready 2037, transport ready 2041 ms after the start began)
first Docker API answer 2060 ms after a client started the engine
```

| Phase (median ms) | Before | After |
|---|---|---|
| `docker.exe` starts, its `/_ping` gets the cached answer, its next request starts the engine | 90 | 98 |
| `wsl.exe` spawned | 71 | 72 |
| distro boot until the agent's `hello` (agent connected, after the start) | 688 | 729 |
| agent: cgroups, then containerd spawned | 36 | 29 |
| containerd spawned → dockerd spawned (containerd ready and `dockerd --validate` in parallel) | 242 | 0 |
| dockerd spawned → `Starting up` | 70 | 174 |
| → `Loading containers: start` | 52 | 62 |
| → `Loading containers: done`: graph driver, nftables cleanup, iptables and ip6tables chains, `docker0` | 735 | 741 |
| → `API listen`: buildkit and the API | 171 | 208 |
| agent connected → agent ready | 1333 | 1240 |
| first answer to the client, after the start | 2086 | 1990 |
| **`docker ps` from a stopped distro** (run medians) | **2187** (2263, 2137, 2174) | **2093** (2093, 2071, 2094) |

"After" is 45 starts from three interleaved series; the `docker ps` row's run medians are those of the first series, the one that alternated with "before". The other two series gave run medians of 2056, 2168, 2089 and 2201, 2124, 2119 ms.

What changed:

- **Prefetch.** After it joined `/wisp/engine`, the agent reads the `containerd`, `dockerd`, `xtables-nft-multi` and `nft` binaries (135 MiB) once in the background, which takes 120–170 ms. WSL detaches the distro's disk when it stops, so every start began with a cold page cache: reading `dockerd` took 60–120 ms right after a start and 0–10 ms the second time. The pages count against `/wisp` and the reclaim 60 s after the start ([#157](https://github.com/arellak/Wisp/issues/157)) returns them.
- **dockerd beside containerd.** dockerd no longer waits for containerd's socket. Its containerd client dials through containerd's dialer, which retries every 10 ms while the socket does not exist ([`pkg/dialer/dialer.go`](https://github.com/containerd/containerd/blob/main/pkg/dialer/dialer.go)); the agent removes a stale socket first, which would send the dial into gRPC's backoff.
- **No `dockerd --validate` for a file dockerd already accepted.** The agent keeps the accepted text and the dockerd binary's identity (device, inode, size, mtime, ctime) in `/etc/docker/.daemon.json.checked` and checks only a changed file or a changed binary.

Each change alone was within the noise (agent connected → agent ready, 15 starts each: 1300 ms with only the prefetch, 1315 ms with only the other two, against 1333 ms before). The prefetch needs the other two: without them, dockerd starts after containerd and the `--validate` run had already brought most of dockerd in.

The floor that remains, about 2.0 s:

- **WSL, 0.73 s:** `wsl.exe` (70 ms) and the distro boot until the agent runs. Measured with `wsl.exe -d <distro> --exec /bin/true`: 0.6–0.75 s from a stopped distro, of which about 0.2 s is the `wsl.exe` round trip that a running distro also costs. Turning off drive automount or GPU support in `wsl.conf` did not change it beyond the noise (8 interleaved boots each, medians 0.74, 0.71, 0.70 s); `C:\Program Files\WSL\wsl.exe` instead of the `System32` stub saved about 20 ms (12 runs each).
- **dockerd's firewall and bridge setup, 0.74 s:** about 110 `iptables`/`ip6tables` calls at 5–7 ms each (a shell loop of the same call takes 1.5 ms), plus the nftables cleanup. The opt-in nftables backend saves about 0.47 s ([#36](https://github.com/arellak/Wisp/issues/36), [Warm start per firewall backend](#warm-start-per-firewall-backend)); the default stays iptables (owner decision).
- **buildkit and the API, 0.2 s** and dockerd's own start, 0.24 s.

Not applied:

- `"ip6tables": false` would drop about half of the `iptables` calls (#36 measured 2.1–2.2 s instead of 2.1–2.9 s), but IPv6 networks would lose their firewall rules: Docker's documentation says that turning off `iptables` or `ip6tables` is "likely to break container networking for the Docker Engine" ([Prevent Docker from manipulating firewall rules](https://docs.docker.com/engine/network/packet-filtering-firewalls/#prevent-docker-from-manipulating-firewall-rules)).
- `"bridge": "none"` skips `docker0`, but then `docker run` without `--network` has no default network.
- `wsl.conf` changes and calling `C:\Program Files\WSL\wsl.exe` directly: no or very small gains, see above.
- Opening the Hyper-V socket during the engine start: finding the VM took 2 ms after `ready`.

### Warm start per firewall backend

Measured for [#191](https://github.com/arellak/Wisp/issues/191) on 2026-12-12 with the same test and setup (release build, `WISP_TEST_WARM_RUNS=5`, agent in its own network namespace), the nftables runs with `WISP_TEST_CONFIG_EXTRA` set to `[docker.daemon]` `firewall-backend = "nftables"`. Three series, each one run per backend, the order alternating (iptables first in series 1 and 3, nftables first in series 2): 15 starts per backend. Other agents' `cargo` builds ran at the same time, so single starts vary by ±0.3 s.

| Median ms | iptables (default) | nftables (opt-in) |
|---|---|---|
| `Loading containers: start` → `done` (dockerd's firewall and bridge setup) | 714 | 249 |
| dockerd spawned → `API listen` | 1153 | 680 |
| agent connected → agent ready | 1194 | 727 |
| **`docker ps` from a stopped distro**, all 15 starts | **2022** | **1531** |
| run medians, series 1, 2, 3 | 2208, 1583, 1759 | 1378, 1529, 1641 |

The nftables backend saves about 0.47 s of dockerd's setup and about 0.5 s of the warm start, which brings the median close to the 1.5 s budget. The default stays iptables; the backend is an opt-in in *Settings > Docker* ([config.md](config.md#firewall-backend)).

The benchmark's warm start ran dockerd in the network namespace that all WSL distros share and with the benchmark's images, networks and build cache. Repeated after the changes above, its median went from 2.94 s to 2.80 s (iptables backend, the default).

## All scenarios (Wisp)

`a / b` is median / peak over the window. Memory in MiB, CPU in % of all 12 logical processors. "Distro cgroup" is the root of the test distro's cgroup namespace; "Engine cgroup" is its `/wisp` subtree. VHDX is the allocated size of the distro's disk.

| Scenario | Runs | Host processes MiB | Host CPU % | vmmemWSL MiB | VM Δ vs idle MiB | VM CPU % | Distro cgroup MiB | Engine cgroup MiB | Engine CPU % | VHDX MiB | Other |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 idle | 3 | 6.5 / 6.6 | 0.00 | 959.5 / 1050.6 | - | 0.28 | - | - | - | 981.6 | distro stopped; wispd.exe 6.5 |
| 2 engine running, 0 containers (#157) | 3 | 13.3 / 13.5 | 0.00 | 1150.1 / 1150.7 | 176.8 | 0.45 | 202.4 / 207.1 | 160.0 / 165.0 | 0.02 | 835.5 | 3.4 s; conhost.exe 1.9; wispd.exe 6.8; wsl.exe 2.9; wslhost.exe 1.6 |
| 2 before #157 | 3 | 13.6 / 13.8 | 0.00 | 1144.2 / 1145.0 | 145.7 | 0.48 | 292.1 / 292.7 | 235.9 / 236.2 | 0.02 | 982.4 | 3.1 s; conhost.exe 1.9; wispd.exe 7.1; wsl.exe 2.9; wslhost.exe 1.6 |
| 3 compose stack | 3 | 13.8 / 14.1 | 0.00 | 1132.3 / 1410.8 | 136.2 | 0.77 | 316.1 / 575.1 | 278.2 / 520.1 | 0.19 | 1005.9 | containers 59.9 MiB; conhost.exe 2.0; wispd.exe 7.3; wsl.exe 2.9; wslhost.exe 1.6 |
| 4a large build | 3 | 14.9 / 17.7 | 0.01 | 2132.6 / 2137.9 | - | 10.00 | 1424.1 / 1427.4 | 1387.5 / 1389.8 | 9.63 | 1898.8 | 95.2 s; conhost.exe 2.0; wispd.exe 8.3; wsl.exe 2.9; wslhost.exe 1.6 |
| 4b idle after the build | 3 | 13.8 / 13.8 | 0.00 | 1000.3 / 1001.5 | 27.7 | 0.45 | 165.4 / 165.9 | 128.3 / 128.7 | 0.02 | 1900.4 | idle shutdown after 303 s; VM right after build 2132 MiB; distro right after build 1421 MiB; conhost.exe 2.0; wispd.exe 7.3; wsl.exe 2.9; wslhost.exe 1.6 |
| 5 warm start to docker ps | 3 | - | - | - | - | - | - | - | - | - | docker ps 2939 ms |
| 6 GUI open on the dashboard | 3 | 25.8 / 25.9 | 0.02 | 1155.4 / 1168.2 | - | 0.57 | 223.7 / 224.3 | 185.4 / 185.4 | 0.02 | 1904.4 | conhost.exe 2.0; wisp-gui.exe 11.2; wispd.exe 8.0; wsl.exe 3.0; wslhost.exe 1.7 |
| 6b GUI closed | 3 | 14.0 / 14.0 | 0.00 | 1154.9 / 1154.9 | - | 0.70 | 223.4 / 223.7 | 185.1 / 185.1 | 0.02 | 1904.4 | conhost.exe 1.9; wispd.exe 7.4; wsl.exe 2.9; wslhost.exe 1.7 |
| wisp CLI (status --json) | 3 | - | - | - | - | - | - | - | - | - | CLI private 0.9 MiB; CLI peak WS 8.1 MiB |

Observations:

- `wispd` alone stays at 6–8 MiB in every state. While the engine runs, the `wsl.exe` that carries the agent and its `conhost.exe` and `wslhost.exe` add about 6.4 MiB on the host.
- Compose stack: the three containers report 60 MiB in `docker stats`; the engine cgroup holds 278 MiB, the `vmmemWSL` delta is 136 MiB. The 520 MiB peak is postgres' first `initdb`.
- Build: 95 s; the engine cgroup peaks at 1.39 GiB, almost all page cache of the 1 GiB layer. 60 s after the build, `gentle` reclaim returns it: the engine is back at 128 MiB and `vmmemWSL` within 28 MiB of its idle level. WSL itself did not shrink the VM, as ADR-012 expects.
- Disk: the VHDX grew from 982 MiB (images pulled) to 1.9 GiB with the build and did not shrink after the image was removed ([#35](https://github.com/arellak/Wisp/issues/35)).
- With the GUI open, the engine's metrics stream to the dashboard; `wisp-gui.exe` is 11.2 MiB and the host CPU of the whole tree 0.02 %.

## Docker Desktop

Docker Desktop 4.26.1 (build 131620, engine 24.0.7; its settings: 2 GiB memory, resource saver on), three runs, measured at 06:17–07:13 on 2026-12-12 after the owner restarted it. The benchmark only used its engine pipe: it created the `wisp-bench-*` objects listed in [Scenarios](#scenarios) and removed them afterwards. The owner's own containers were stopped. Medians of three runs:

| Scenario | Runs | Host processes MiB | Host CPU % | vmmemWSL MiB | VM Δ vs idle MiB | VM CPU % | VHDX MiB | Other |
|---|---|---|---|---|---|---|---|---|
| 1 idle | 3 | 235.7 / 236.4 | 0.05 | 1068.3 / 1068.3 | - | 0.96 | 29408.0 | Docker Desktop.exe 106.9; com.docker.backend.exe 86.1; com.docker.extensions.exe 17.4; com.docker.build.exe 9.4; docker.exe 7.0; wsl.exe 1.6 |
| 3 compose stack | 3 | 260.0 / 297.6 | 0.54 | 1780.9 / 1798.4 | 705.3 | 1.27 | 29408.0 | containers 80.0 MiB; Docker Desktop.exe 119.8; com.docker.backend.exe 104.9 |
| 4a large build | 3 | 248.2 / 281.5 | 0.25 | 2773.1 / 2784.6 | - | 10.76 | 29408.0 | 103.0 s; com.docker.backend.exe 112.0 |
| 4b idle after the build | 3 | 257.5 / 258.6 | 0.05 | 984.2 / 985.5 | -84.1 | 0.74 | 29408.0 | VM right after build 3355 MiB |

Side by side (medians; Wisp from [All scenarios](#all-scenarios-wisp)):

| | Wisp | Docker Desktop |
|---|---|---|
| Host processes, idle | 6.5 MiB | 235.7 MiB |
| Host processes, compose stack running | 13.8 MiB | 260.0 MiB |
| Engine in the VM while idle | none (distro stopped) | always running |
| `vmmemWSL` growth for the compose stack | 136.2 MiB, engine start included | 705.3 MiB, engine already running |
| Large build | 95.2 s, `vmmemWSL` 2133 MiB | 103.0 s, `vmmemWSL` 2773 MiB |
| 5 min after the build | engine 128 MiB, then idle shutdown | `vmmemWSL` back to 984 MiB, engine keeps running |

Notes:

- The `vmmemWSL` columns of the two products come from different sessions, with different other distros running, so compare the deltas, not the absolute values. Docker Desktop's VM part cannot be split from the rest of `vmmemWSL`: its cgroup columns are empty.
- The VHDX column is Docker Desktop's data disk with the owner's existing images, not a fresh install, and says nothing about the benchmark.
- Docker Desktop also gave the build's memory back to Windows within 5 minutes (3355 → 984 MiB).
- Its host processes stay at about 236–260 MiB in every state, against 6–15 MiB for Wisp. The window was closed; it would add more when open.

## Machine

- AMD Ryzen 5 3600 (6 cores, 12 logical processors), 32 GiB RAM, Windows 11 Pro 10.0.26300.
- WSL 3.0.5.0, kernel 6.18.58.1-1, default `.wslconfig` (not read or changed by the benchmark).
- Engine in the test distro: Docker Engine 29.10.2 from `wisp-distro-0.1.1`. Docker CLI 29.10.2 with the bundled compose and buildx.
- Docker Desktop 4.26.1.131620, running throughout (its two distros run in the same VM). During the Wisp runs its engine was unreachable; it was restarted for its own runs.
- Load: the benchmark waited 22 min for other builds to finish; none ran during the measurement. Other agents may have used the machine otherwise. The #157 re-measure waited its 15 min (`--wait-minutes 15`) and ran with three other `cargo` processes still running; it used a distro tarball built from the #157 agent.

## Caveats

- **Shared VM.** Docker Desktop's distros ran in the same WSL VM all the time, so `vmmemWSL` was about 0.85–1.0 GiB before Wisp started anything, and the VM floor "with no other distro running" that ADR-013 asks for could not be measured. The `vmmemWSL` deltas include whatever Docker Desktop did in between.
- **Cold start** was measured by hand, not by `cargo xtask bench`, at 130192a with the release build and the distro built from that commit. Each run: `wisp stop`, `wsl --shutdown`, wait until no `vmmem` process is left and no distro runs (Docker Desktop did not restart its distros), then time `docker ps` against wispd's pipe. The agent reported dockerd ready 1.36–1.81 s after its config; the rest is VM boot, distro start and the agent handshake. It was not measured again after #158's changes, because that needs `wsl --shutdown`. On a cold VM the host's file cache does not hold the engine's disk either, so the prefetch should save more than the 0.1 s of a warm start, and the cold log showed the `--validate` gate (340–475 ms) holding dockerd back after containerd was ready (263–543 ms); an estimated 0.1–0.3 s, which leaves the cold start at about 5.2–5.4 s.
- **Durations.** The scenarios use the issue's durations (5 min engine, 10 min compose, 5 min idle after the build). The idle scenario is 60 s; the engine and build-idle results are their last 60 s.
- **Idle shutdown** is off (`engine.idle_timeout = 0`) except after the build, so that the engine stays up for the 5-minute scenario. The engine therefore ran with a non-default setting in scenarios 2, 3 and 6; the setting does not change its memory.
- **GUI close** is simulated by ending `wisp-gui.exe`; the 0 MB row only shows that nothing of it stays behind.
- **The CLI** lives about 50 ms; its private working set is read every 2 ms and can miss the last allocations, so the peak working set (which includes shared DLL pages) is the number compared with the budget.
- **Release build** of the commit under test, with the distro tarball built the day before from the same agent sources.


## Method

`cargo xtask bench --target wisp|docker-desktop` runs each scenario three times (`--scenario engine-idle` runs only scenarios 1 and 2, for Wisp) (`--runs`) and reports the median run. A sampler thread reads, once a second:

- **Host processes:** the private working set (`PROCESS_MEMORY_COUNTERS_EX2.PrivateWorkingSetSize`, the "Memory" column of Task Manager) and the CPU time of the product's process tree. For Wisp, the tree is `wispd.exe` and everything it started (the `wsl.exe` that carries the agent, its `conhost.exe` and `wslhost.exe`), plus `wisp-gui.exe` while it is open. For Docker Desktop, it is `Docker Desktop.exe`, the `com.docker.*` processes, `vpnkit*` and their children.
- **The WSL VM:** private working set, working set and CPU time of `vmmemWSL`.
- **The engine inside the VM (Wisp only):** one long-lived `wsl.exe -d <test distro>` prints the distro's `memory.current` (the root of its cgroup namespace) and the engine's `/sys/fs/cgroup/wisp/memory.current` and `cpu.stat` once a second. It runs only while the engine runs, so it never keeps a stopped distro alive.
- **Disk:** the allocated size of the engine's VHDX (`GetCompressedFileSizeW`).

CPU is the share of all logical processors (Task Manager's convention), averaged over the window. Memory is the median over the window; the "peak" columns are the maximum sample.

### What "attributable" means on a shared VM

All WSL distros run in one utility VM, so `vmmemWSL` contains Docker Desktop's distros, the user's distros and Wisp's together. The report gives two views:

1. **The engine's own cgroup** (Wisp): the distro's `memory.current` and the engine's `/wisp` subtree. This is what ADR-012 caps and reclaims, and what ADR-009 calls "attributable to the `wisp` distro".
2. **The `vmmemWSL` delta:** the median of the scenario minus the median of the idle scenario of the same run, taken a few minutes apart. Any other activity in the VM in between (here: Docker Desktop and other agents' builds) lands in the delta too, so it is noisy and can be negative.

### Scenarios

| # | Wisp | Docker Desktop |
|---|---|---|
| 1 idle | `wispd` running, engine stopped and its distro terminated; 60 s | Docker Desktop idle, no benchmark containers; 60 s |
| 2 engine running | `wisp start`, 0 containers; result = the last 60 s of 5 min | same state as 1 (Docker Desktop's engine always runs) |
| 3 compose | `postgres:16-alpine` + `redis:7-alpine` + a `node:22-alpine` app that pings both every second; 30 s settle, then 9.5 min | same |
| 4 build + idle | `docker build` of a 1 GiB random layer plus a gzip pass; then 5 min idle, result = the last 60 s. Idle shutdown is set to the default 5 min here and the time to the distro stopping is recorded | same, no idle shutdown |
| 5 warm start | `wisp stop` (VM stays up because other distros run), then the time of the first `docker ps`, 5 per run | not measured: Docker Desktop is never restarted by the benchmark |
| 6 GUI | `wisp-gui --page dashboard` with the engine running; 15 s settle, 60 s; then the process is ended and the tree is sampled again | not measured: the benchmark does not open Docker Desktop's window. Its UI processes run in the background anyway and are part of row 1 |
| CLI | `wisp status --json`, its private and peak working set read every 2 ms while it runs, 5 per run | – |

Everything the benchmark creates is named `wisp-bench-*` (compose project, volumes, network, build tag) and removed by exact name; on Docker Desktop, pulled images are removed only if the engine did not have them before, and build cache records are removed by their IDs. Wisp runs from a release `wispd` in a disposable `wisp-test-bench-*` distro with its own `WISP_HOME`, pipes and `DOCKER_CONFIG`; the distro is unregistered at the end, also on failure.

Before measuring, the benchmark waits up to 90 min (`--wait-minutes`) for other `cargo`, `rustc` and `link` processes to finish, and records the ones still running.

## Reproduce

```powershell
cargo build --release -p wispd -p wisp-cli -p wisp-gui
cargo xtask fetch-cli
cargo xtask build-distro
cargo xtask bench --target wisp
cargo xtask bench --target wisp --scenario engine-idle   # idle and engine running only, about 20 min
cargo xtask bench --target docker-desktop   # Docker Desktop must already be running
```

Shorter runs: `--idle`, `--engine`, `--compose`, `--build-idle`, `--gui` and `--tail` take seconds, `--runs` and `--warm-starts` counts. Results go to `target/bench/<target>-<unix time>.json` (every run and window) and `.md` (the summary table).
