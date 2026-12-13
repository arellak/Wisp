# Wisp on Windows · Startup, container workloads and image builds

13 December 2026 · Installed Wisp 0.1.0 · Windows 11 x64 · One development PC

## Executive summary

- **A new Wisp daemon and engine reached `docker ps` in 4.37 s on C.** With the daemon already resident, a stopped engine took 2.17 s. Docker Desktop took 13.55 s and 10.58 s. WSL was up throughout. Desktop reported running containers during launch two, so I stopped there. Treat the two Desktop times as context for this PC. [1](paired.csv) [5a](desktop-first.csv) [5b](desktop.csv)
- **The GUI opened quickly.** With a running engine, a dashboard window appeared in 132 ms, answered a Windows message in 199 ms and exited in 49 ms after a normal close request. A standalone test daemon answered IPC in 37 ms. [10](daemon.csv) [11](gui.csv)
- **One sleeping container added about 6.3 MiB inside WSL and five added 27.1 MiB** using differences within each round. The Windows daemon stayed near 6.8 MiB. Median `docker ps` stayed around 130–135 ms with zero to five sleepers and rose to 144 ms with a half-core CPU job. [6](windows.csv) [7](queries.csv)
- **Preserve the build cache.** A synthetic 64 MiB build with no other test container fell from 8.03 s to 0.85 s unchanged or 1.29 s after a late file edit. Pulling Alpine, Redis and nginx into an empty store took 3.20, 5.87 and 8.96 s respectively. Rechecking an existing tag still took about 1.2 s. [12](pulls.csv) [13](builds.csv)

> **Follow-ups.** The 2.7 s spent before the agent launch on a new daemon was traced to reading the whole engine bundle for its release stamp and fixed in [#289](https://github.com/arellak/Wisp/issues/289). The BuildKit health-check log entries come from dockerd after every build whose client closed its session. They appear just as often without the relay, so wispd now logs them at debug level ([#290](https://github.com/arellak/Wisp/issues/290)).

For startup work, instrument the checks before the agent launches and containerd readiness first. Those two phases accounted for 21.94 s of the 24.84 s slowest initial launch on G. The daemon IPC and GUI measurements are much smaller. The initial series overlapped development activity, so this is a lead for profiling. [4](phases.csv)

## From launch to a usable engine

![Each individual launch, with the WSL VM already up](starts.svg)

| Wisp path | n | Start to ps, s | Stop scope | Stop, ms |
| --- | ---: | ---: | ---: | ---: |
| C · new daemon | 10 | 4.372 (3.663–4.991) | Engine | 370 (276–578) |
| C · resident daemon | 10 | 2.170 (1.494–2.398) | Daemon | 395 (311–518) |
| G repeat · new daemon | 5 | 10.621 (4.771–12.901) | Engine | 401 (333–504) |
| G repeat · resident daemon | 5 | 3.356 (2.773–11.539) | Daemon | 434 (361–523) |
| G initial · new daemon | 10 | 8.948 (4.769–24.841) | Daemon | 461 (415–632) |
| G initial · resident daemon | 9 | 3.110 (2.652–4.210) | Engine | 414 (354–520) |

Times are medians with the observed minimum and maximum. Starting a fresh daemon includes process launch, the control handshake and the first successful `docker ps`. For a resident daemon, the timer starts at `docker ps` with the test distro stopped. In the stop column, “Daemon” times `wisp shutdown` until process exit, including engine shutdown. “Engine” times `wisp stop` until CLI exit, leaving the daemon alive. I verified the distro stopped separately.

On C, every measured pair began with a fresh daemon. I stopped its engine, waited a second and timed a second start with that daemon still available. The **median within-pair saving was 2.16 s**. The VM was already running for all starts. The 3 s [ADR-009](../../adr/009-resource-budget.md) warm-start target applies to the resident path. 10 of 10 C samples finished within it. [1](paired.csv)

The initial G run ranged from 4.77 to 24.84 seconds for a fresh daemon. Its slowest launch spent 16.77 s before the agent carrier launched and another 5.18 s between the agent connection and containerd readiness. G also hosted ongoing compilation. The follow-up disabled the tray and repeated a C–G–C sequence five times. Each G pair sat between two C pairs. G's median fresh start was 10.62 s in that repeat, with a 4.77–12.90 s range. Host load, disk activity and test order can all affect these results. [2a](full.csv) [2b](lazy.csv) [3](paired-g.csv)

The second G follow-up pair overlapped the cleanup of my temporary Go build cache on G, an additional source of I/O. It took 12.90 s and 11.54 s. Keeping the full series above, the sensitivity check excluding that pair gives 7.84 s fresh and 3.08 s resident on G. The initial series had already shown similar stalls before this cleanup.

### Where the engine time went

| Daemon | Pre-launch | To agent | To containerd | To dockerd | To transport | Internal total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| C · new | 2724 | 164 | 212 | 941 | 18 | 4124 |
| C · resident | 94 | 626 | 240 | 990 | 16 | 2029 |
| G-repeat · new | 2982 | 198 | 1586 | 2142 | 19 | 10367 |
| G-repeat · resident | 94 | 1038 | 765 | 1266 | 14 | 3222 |
| G · new | 3284 | 174 | 2957 | 1719 | 18 | 8685 |
| G · resident | 148 | 781 | 737 | 1265 | 14 | 2940 |

These are successive intervals in milliseconds derived from the supervisor's logs. The last column is the median total measured inside the supervisor. Medians need not sum. The external process times above also include the client and other work outside this clock. “Pre-launch” covers the time before Wisp spawns the agent carrier. A new daemon checks WSL and checks the installed distro release against the bundle. This can start the distro before the agent launch. A resident daemon can reuse the checks. The code paths are in [supervisor.rs](../../../crates/wisp-platform/src/engine/supervisor.rs) and [backend.rs](../../../crates/wisp-platform/src/wsl/backend.rs). [4](phases.csv)

On G the first `docker ps` under a separately launched daemon took 5.39 s. It included first-use checks, so the table separates it from the nine subsequent starts. All ten together had a median of 3.13 s. One setup pair per drive and the first G fresh-daemon setup run are recorded as cycle 0. The follow-up `wsl --import` calls took 3.61 s on C and 19.89 s on G. They exclude wrapping and launching the agent. Neither is an end-to-end install time.

### Docker Desktop 4.26.1 on this PC

| Launch | First successful ps | ps attempts | Visible window | Clean app quit |
| --- | ---: | ---: | ---: | ---: |
| 1 | 13.551 s | 34 | Unmeasured | Unmeasured |
| 2 | 10.581 s | 25 | 3.998 s | 1.895 s |

I launched the installed application and retried `docker ps` every 80 ms after a failed process exited. The first successful exit is an upper bound on API readiness. In the second run the successful CLI call itself lasted 3.47 s. Twelve additional calls across the two launches took a median 155.7 ms. Desktop had existing data and reported running containers during launch 2, so I ended the series there. These are two observations under different workload conditions from Wisp. They do not support a general speed ratio. [5a](desktop-first.csv) [5b](desktop.csv) [5c](desktop-queries.csv)

On run 1 the installed DockerCli shutdown command stopped the engine. Its log shows 1.615 s for the engine stop request. The desktop processes remained, so I invoked the same local `/app/quit` action as the tray menu. The first result comes from the timing console and engine log because the original recorder timed out waiting for app exit. Run 2 timed the app quit directly to the disappearance of its main desktop and backend processes. Both quits completed normally. I restored and verified the original Docker context. No image pulls, builds or workspace changes were requested of Desktop.

The second launch's window was visible after 4.00 s, **6.58 s before the CLI succeeded**. That is a full application launch, whereas Wisp's GUI table measures opening the window on an existing daemon. Early private working set for the observed Desktop, backend, build, extensions and vpnkit processes was 268.4 and 275.5 MiB across six snapshots per launch. Those figures exclude the shared VM and unmeasured helper processes. For a longer idle comparison, the [earlier host process measurements](../../benchmarks.md#docker-desktop) found 235.7 MiB for Desktop with engine running versus 13.3 MiB for Wisp with engine running and GUI closed, including Wisp's WSL helpers.

**Cold VM starts.** The shared WSL VM stayed up. I left other sessions alone. The project's [prior three natural cold starts](../boot.csv) from December 12 took 4.88–5.46 s, median 5.33 s, for a resident Wisp daemon and empty engine. This historical figure is separate from all new results.

## The Windows daemon and GUI

| No engine running | n | Median ms | p95 ms | Min ms | Max ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Start wispd to IPC state reply | 20 | 36.9 | 47.9 | 28.5 | 49.8 |
| Run wisp status --json | 20 | 68.8 | 92.3 | 55.4 | 92.4 |
| Run wisp shutdown to CLI exit | 20 | 57.4 | 70.2 | 45.4 | 79.1 |
| Run wisp shutdown to daemon exit | 20 | 72.7 | 88.3 | 57.9 | 99.6 |

`wispd` reached the first valid IPC handshake and state response in 36.9 ms at the median. Private working set shortly after startup was 5.83 MiB. The shutdown CLI can return before the process has exited. The two stop rows measure from the same command launch. [10](daemon.csv)

| Engine | Cycles | Visible, ms | Responding, ms | Close, ms | GUI MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| Stopped | 10 | 109 (91–148) | 146 (124–290) | 43 (37–77) | 11.25 |
| Running | 10 | 132 (102–153) | 199 (144–618) | 49 (37–75) | 11.51 |

The GUI tests launched the dashboard directly with a resident test daemon. A Windows window enumeration loop checked for a visible client area larger than 350 × 240 pixels approximately every 5 ms. “Responding” includes a synchronous `WM_NULL` round trip. It measures the window thread's response, without verifying that the last widget or container was painted. Memory was sampled about one second later. Close uses `WM_CLOSE` through normal process exit. The test confirmed the daemon and engine state survived each close. The slowest running-engine response was 618 ms, despite a 199 ms median. [11](gui.csv)

The first standalone GUI preflight, before a test distro existed, took 917 ms to show a window. An installed-distro preflight took 98 ms. Neither is pooled with the ten measured cycles per state. One unprimed observation cannot establish a typical first-launch penalty.

## What changes when containers are running?

One sleeper raised the median within-round difference by **6.3 MiB** in the Wisp cgroup. Five raised it by **27.1 MiB**. A container holding 64 MiB in shared memory raised it by **71.2 MiB**. The Windows daemon stayed in a narrow band. These differences include cache and engine activity. The empty baseline drifted from 171.9 to 186.7 MiB across three rounds, so small changes are hard to attribute. [6](windows.csv)

### Windows and Linux memory in MiB

| Workload | Runs | wispd | Engine | Containers | Whole group | Group range |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| No containers | 3 | 6.79 | 178.43 | 0.98 | 179.46 | 171.9–186.7 |
| 1 sleeper | 3 | 6.78 | 182.91 | 2.68 | 185.65 | 182.0–185.8 |
| 5 sleepers | 3 | 6.78 | 198.20 | 8.43 | 206.61 | 201.1–208.3 |
| Half-core CPU | 3 | 6.79 | 182.32 | 2.90 | 185.50 | 172.6–192.8 |
| 64 MiB in /dev/shm | 3 | 6.77 | 183.46 | 66.67 | 250.66 | 248.7–256.5 |

The Windows column is private working set for the test daemon alone. The three Linux columns cover the engine processes, the container subtree, and their parent `/sys/fs/cgroup/wisp`. The parent includes both and some residual accounting. Each column gives the median of three window medians. Group range spans those three medians. Comparing each condition to the empty window **in the same round** before taking the median gives the differences above. Shared memory counts as file memory on Linux.

### CPU as a percentage of one logical core

| Workload | wispd | Engine | Containers | Whole group |
| --- | ---: | ---: | ---: | ---: |
| No containers | 0.00 | 0.25 | 0.00 | 0.25 |
| 1 sleeper | 0.00 | 0.33 | 0.00 | 0.33 |
| 5 sleepers | 0.00 | 0.48 | 0.03 | 0.51 |
| Half-core CPU | 0.00 | 0.25 | 49.95 | 50.20 |
| 64 MiB in /dev/shm | 0.00 | 0.26 | 0.00 | 0.26 |

The half-core job consumed 49.95% of one core. The whole cgroup used 50.20%, or 4.18% of this 12-thread host. CPU is the change in cgroup usage or process CPU time divided by elapsed time, then the median across windows. Windows process CPU counters advanced in roughly 15.6 ms steps. A displayed 0.00 can mean the counter did not advance in a short window.

### Command latency with the dashboard closed

| Workload | n each | ps median | ps p95 | status median | status p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| No containers | 30 | 134.9 | 192.0 | 55.5 | 85.9 |
| 1 sleeper | 30 | 130.2 | 155.9 | 53.3 | 71.2 |
| 5 sleepers | 30 | 132.9 | 170.2 | 55.0 | 81.7 |
| Half-core CPU | 30 | 144.1 | 178.5 | 59.5 | 88.6 |
| 64 MiB in /dev/shm | 30 | 126.5 | 189.9 | 51.2 | 69.0 |

All values are milliseconds. I ran the two queries in alternating order after each quiet sampling window. The CPU job moved the median of `docker ps` by +9.2 ms against the empty engine. The run ranges overlap. The data offers little evidence that one or five sleeping containers made either command slower. These timings include the Windows CLI. [7](queries.csv)

### Keeping the dashboard open

| Workload | Runs | GUI MiB | wispd MiB | GUI CPU | wispd CPU | Group MiB | ps ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| No containers | 2 | 11.71 | 7.55 | 0.26 | 0.00 | 188.37 | 126.4 |
| 1 sleeper | 1 | 11.54 | 7.47 | 0.00 | 0.00 | 193.70 | 148.0 |
| 5 sleepers | 1 | 11.69 | 7.64 | 0.21 | 0.21 | 215.90 | 134.0 |
| Half-core CPU | 1 | 11.70 | 7.51 | 0.73 | 0.00 | 194.15 | 141.6 |

These shorter observations used the same workloads after the three rounds, with empty windows at both ends. Each had 5 s to settle, about 16 s of sampling, then six calls per command. CPU is still relative to one core. Treat differences as exploratory because only the empty case was repeated. [8](gui-loaded.csv)

### Starting, using and removing a local container

| Command | n | Median ms | Range ms |
| --- | ---: | ---: | ---: |
| create | 15 | 200.2 | 182.0–276.0 |
| start | 15 | 357.8 | 337.1–416.3 |
| exec echo OK | 15 | 234.0 | 221.4–277.5 |
| stop | 15 | 245.6 | 217.8–263.6 |
| rm | 15 | 144.1 | 129.7–163.6 |
| run --rm echo OK | 15 | 515.0 | 483.5–577.5 |

Each sequence created a container with `--init`, started a sleeping process, ran `echo OK`, stopped it with a two-second grace period, verified it avoided exit 137, then removed it. A separate `docker run --rm --pull=never --network none … echo OK` measured the whole short task in one command. Every iteration checked the output and verified zero running containers. [9](operations.csv)

## Pulling an image versus rechecking it

![Time to pull three public images with empty and populated stores](pull-times.svg)

| Image | Layers | Local MiB | Empty store, s | Present, s |
| --- | ---: | ---: | ---: | ---: |
| `alpine:3.22` | 1 | 7.9 | 3.20 (3.12–3.49) | 1.19 (1.10–1.26) |
| `redis:7-alpine` | 7 | 37.7 | 5.87 (5.29–6.98) | 1.19 (1.15–1.23) |
| `nginx:alpine` | 8 | 65.9 | 8.96 (8.12–9.44) | 1.16 (1.09–1.18) |

Each tag had five new pulls and five immediate retries. I rotated the order, verified the local store was empty before each new pair, checked the CLI's fresh or up-to-date result, verified the reported SHA-256 digest against the local image and checked the digest stayed constant across rounds. The temporary engine removed the image after each pair. Sizes are local image sizes, so dividing them by time would misstate network throughput. [12](pulls.csv)

These were live, anonymous Docker Hub pulls. A private loopback HTTPS tunnel connected the isolated guest to the registry and its download hosts. It did not terminate TLS or cache responses. DNS, registry latency, TLS, download, verification, unpacking and the client all affect wall time. A repeat pull still checks the remote tag. Some pull and G startup measurements overlapped. Desktop was already closed.

## Image builds and memory after the build

| Background container | Rebuild, s | Full cache hit, s | Changed file, s |
| --- | ---: | ---: | ---: |
| none | 8.03 (8.01–8.55) | 0.85 (0.83–1.17) | 1.29 (1.25–1.47) |
| sleep | 8.13 (7.97–8.29) | 0.90 (0.87–0.93) | 1.27 (1.26–1.39) |
| cpu | 8.31 (7.89–8.68) | 0.88 (0.82–0.97) | 1.25 (1.22–1.27) |

Each cell gives the median and range of three `docker build` commands using BuildKit. The same background job stayed up through all three modes. In this small test, **cache reuse saved more time than removing a background container**. The three fresh build ranges overlap. Treat the 0.28 s gap between the CPU and empty medians as an observation, with no established cause. [13](builds.csv)

I primed the builder once with 1 MiB. A fresh build changed a marker in both costly RUN steps, generated a 64 MiB layer from `/dev/urandom`, hashed it and streamed it through `gzip -1`. BuildKit could reuse the local base. I then repeated the same build and finally changed a tiny file copied after the heavy steps. That reran the copy and final checksum while keeping the expensive layers. The timed interval includes buildx startup and local export. I ran each image outside the timer to verify the blob size and file contents.

**Log caveat.** All 30 builds including warm-up and the large pair completed and passed the output checks. The daemon log also contained 60 fatal BuildKit session health-check messages about reopening a single-use connection. That is a count of log entries. Similar messages were [previously recorded with successful API checks](https://github.com/arellak/Wisp/issues/32#issuecomment-7650807424). Their cause and any impact on timing remain unverified.

### How much memory came back?

![Wisp memory during the large build and recovery window](recovery.svg)

A single 1 GiB version took **105.30 s** to rebuild and **1.09 s** unchanged. The test disk already contained cache from the nine small build sequences. The initial cgroup reading was 837 MiB. The highest one-second sample was **1,902 MiB**, including 1,782 MiB of file cache. The test daemon's sampled Windows private working set reached 10.7 MiB. [14](samples.csv)

The largest one-sample decrease during the idle window was 1,896 to 497 MiB around second 66. The final ten samples had a median of **285 MiB**. Wisp logged a light reclaim at that point. The agent measured 204 MiB immediately after reclaim, then the group grew again. The shared VM's working set dropped from 3,510 to 2,038 MiB across Wisp's own before and ten-second-after readings. Other WSL activity also contributes to this change. [Reclaim log values](reclaim.csv)

Allocated VHDX size was 1,004 MiB before the large build and 2,060 MiB just after it. The readings use the Windows file allocation API. The entire test disk was disposable. The project's [earlier matched 1 GiB comparison](../../benchmarks.md#docker-desktop) recorded 95.2 s for Wisp and 103.0 s for Desktop, three runs each on December 12. Different base layers, steps and host conditions rule out pooling those results with today's run. Desktop was only authorized for lifecycle timings today.

### Does an idle container keep Wisp alive?

Yes in this test. I shortened the timeout in the test home from the normal 5 minutes to **30 seconds**. After 42.0 s with a single sleeping container and no intervening client calls, both the engine and container were still running. Once the container was stopped and removed, I verified an empty list. The engine reported stopped 38.15 s after that final call. I checked the state via Wisp IPC about every 250 ms and confirmed the distro had exited. The next `docker ps` woke the same populated test engine in 3.16 s. This single shortened check exercises the policy. The [older benchmark](../../benchmarks.md) measured the actual default at 303 s. [15](idle.csv)

## Measurement notes and data

- **System.** Windows 11 Pro 10.0.26300.10248, Ryzen 5 3600, 12 logical processors, 31.9 GiB usable RAM, WSL 3.0.5.0, kernel 6.18.58.1-1. The measurements used the installed x64 Wisp 0.1.0 MSI, protocol 1.10, distro 0.1.1 and Moby 29.10.2. The installed binaries are identified by [SHA-256](binaries.csv). The working tree contained unrelated edits. Its current commit does not establish binary provenance.
- **Clients.** Both products used Wisp's bundled Docker 29.10.2 CLI, a private Docker configuration and explicit named pipes. Desktop 4.26.1 build 131620 reported engine 24.0.7. Wisp used an isolated `wisp-test-*` distro, private IPC, temporary home, iptables and a 2 GiB engine cap. Idle shutdown was disabled outside the explicit idle check. The guest agent ran under `unshare -n` like the repository's [warm-start test](../../../crates/wispd/tests/warm_start_wsl.rs). This changes networking relative to a normal install. The container workloads used a local, checksum-verified Alpine 3.25.0 minirootfs imported as an image with container networking disabled.
- **Load.** The original Wisp session stayed in place. Background development processes ran during the tests. In the 10 C pairs, system CPU busy time during the first starts ranged from 32.2–75.3% across all processors, including the benchmark. The CSV `builds` columns count visible cargo, rustc, link and cl processes at sample time. They do not measure utilization or capture every compiler. Desktop, the initial G tests, and the interactive GUI runs used the tray. Subsequent load, build and paired drive tests disabled the test tray.
- **Resource sampling.** One WSL reader in the test distro sampled the Wisp cgroup and its two children roughly once a second. Windows used `K32GetProcessMemoryInfo` with `PROCESS_MEMORY_COUNTERS_EX2.PrivateWorkingSetSize`. The Wisp host figures cover only the named processes. Exclude WSL helpers, other apps and the shared VM when reading them. The 13-second quiet windows followed a 72-second initial settle and two seconds after workload changes. The runs varied the order of the five conditions. Test containers used `--init`, a 160 MiB limit, a sleeping process, a continuous SHA-256 job capped at 0.5 CPU, or a verified 64 MiB file in shared memory. The GUI measurements followed the headless rounds. Memory samples are MiB, with 1 MiB = 1,048,576 bytes. The project uses decimal MB for budgets, so 200 MB is 190.7 MiB. Short samples are not a full five-minute budget test.
- **Timing.** Wall times use a monotonic high-resolution clock. The timer includes launching the relevant Windows client and collecting its output unless stated otherwise. Ranges give actual extrema. p95 uses nearest rank and is reported only at n ≥ 20. The [timing summary](timings.csv) also gives arithmetic means and median absolute deviations. The raw G lazy file includes its first verification call. The resident row above takes cycles 2–10. Cycle 0 and GUI preflights remain in raw files for audit.
- **Audit trail.** [Window summaries](windows.csv) derive from [raw samples](samples.csv). `total`, `engine`, `containers`, `file`, `anon`, and `shmem` are bytes in the raw samples and MiB in window summaries. The phase intervals are in milliseconds. The local [summary script](summarize.py) rebuilds the aggregates. [Report tables](results.py) identify each filter. Only the test distros and private processes were cleaned up.
