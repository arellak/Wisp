# Wisp Fast after the saved image optimization

15 December 2026 · [Explore all four builds](../2026-12-15-peer/index.html) · [Start Fast](../../fast.md#persistent-fast-disk) · [Run the HTTP example](../2026-12-15-peer/README.md#try-it-locally)

A prepared job that fetched one local HTTP response finished in **38.53 ms** at the median. All 60 calls finished in under 100 ms. A Docker container that fetched the response and was then removed took **401.91 ms** at the median. Use Fast tasks for short commands that can run unprivileged with only one trusted local service. Use Docker or Compose when container identity, service management or a full network matters.

The latest change also made **checking a saved Alpine filesystem 30.1% faster** after a clean restart, from 125.47 to 87.67 ms at the median in the controlled comparison. Fast ships with the Windows client and the Linux agent. The disk retains Docker data across sessions. No separate Linux installation is necessary.

## The 100 ms goal

Only cases whose baseline median was **above** 100 ms qualify. The 34 original operations include the primary 15. The ten later checks were selected against the earlier Fast build. The peer experiment below has a separate baseline and cannot raise the original score. [All 44 scores](score.csv) include both independent profile medians and the number of individual calls under 100 ms.

| Set | Previous disk median under 100 | New median under 100 | New p95 under 100 | Upper bound of new median under 100 |
|---|---:|---:|---:|---:|
| Primary | 12/15 | 12/15 | 12/15 | 12/15 |
| All original | 19/34 | 19/34 | 19/34 | 19/34 |
| Later checks | 7/10 | 8/10 | 8/10 | 8/10 |

The original median counts held steady. The newly qualifying operation in the later checks was preparing a saved image after restart. Connecting a Docker container to a bridge also crossed below 100 ms at p95 by just 0.073 ms, with one of 20 calls above budget. Disconnecting went in the other direction, from 124.15 to 137.51 ms at the median. These runs used the same Docker network implementation, so the comparison alone cannot establish what caused that difference.

The [previous persistent build](../2026-12-15-persistent/score.csv) supplies the comparison column. The original qualification data come from the [first Fast measurements](../2026-12-15-fast/score.csv). Twenty warm observations per case came from ten rounds on each of two new profiles. Timings below are in milliseconds. “Under 100” counts individual observations.

| Operation | Baseline | Previous disk | New median | New p95 | Under 100 |
|---|---:|---:|---:|---:|---:|
| Create container | 200.20 | 47.75 | 46.73 | 57.07 | 20/20 |
| Start container | 357.82 | 83.38 | 81.28 | 85.86 | 20/20 |
| Exec echo | 233.97 | 18.81 | 17.84 | 19.31 | 20/20 |
| Four exec calls together | 303.23 | 27.29 | 26.75 | 31.46 | 20/20 |
| Stop container | 245.61 | 72.94 | 74.93 | 80.28 | 20/20 |
| Remove container | 144.14 | 12.73 | 12.23 | 15.50 | 20/20 |
| Run echo and remove, network off | 514.96 | 211.56 | 206.32 | 295.79 | 0/20 |
| Run true and remove, default bridge | 718.46 | 401.77 | 391.27 | 420.87 | 0/20 |
| Uncached build with three RUN steps | 2,296.36 | 1,198.41 | 1,172.89 | 1,244.23 | 0/20 |
| Create Docker bridge | 154.00 | 42.70 | 42.88 | 57.27 | 20/20 |
| Connect running container | 208.24 | 85.48 | 84.51 | 99.93 | 19/20 |
| Disconnect running container | 224.34 | 124.15 | 137.51 | 152.73 | 1/20 |
| Run using an existing container network | 325.91 | 177.45 | 171.51 | 190.97 | 0/20 |
| Prepare saved image after restart | 672.64 | 120.51 | 76.32 | 83.75 | 20/20 |

The [primary comparison](primary.csv) includes a separate `docker.exe` control for 14 cases. Starting `docker --version` alone took 114.15 ms at the median. We timed whole commands without subtracting that cost. The Fast client stays resident in PowerShell. Both Docker run cases wait for removal. Both build clients load the result. Creating the three-step build archive alone took 1.51 ms.

The additional cases verify five services, terminal and binary I/O, layer contents, three-service Compose with private DNS and volumes, and Docker network and volume state. The [captured output checks](additional-checks.csv) matched 264 calls including warmups. The [interactive table](../2026-12-15-peer/index.html#baseline) shows every case still taking 100 ms or more. Timings are available for [primary calls](primary-samples.csv) and [additional calls](additional-samples.csv).

Some of the slower cases include substantial work inside the container. A 4 MiB binary round trip took 40.68 ms through an existing container and 263.52 ms with creation and removal. The full hashing and file workload took 2,137.81 ms, with a median of 1,885.00 ms inside the guest just to hash 192 MiB. The guest uptime clock used for this last figure has 10 ms resolution.

## One local service

The agent starts a new unprivileged process with crun and a private writable layer for each task. `--peer PORT` reaches one service listening on the Fast engine's own loopback. A disposable network has no default route. The `--bridge` variant adds a second namespace and a virtual Ethernet pair. Tasks stay offline by default. Every measurement includes shutdown of the relay, cleanup of the job and replenishment of any network reserve. The 4-job rows time the entire group.

| HTTP workload | Original peer build | New median | New p95 | Under 100 |
|---|---:|---:|---:|---:|
| One local peer | 37.75 | 38.53 | 45.15 | 60/60 |
| One local peer, resolve image tag | 40.49 | 40.15 | 46.18 | 60/60 |
| Private bridge | 101.59 | 81.87 | 113.97 | 50/60 |
| Private bridge, allocate on demand | 107.88 | 87.93 | 120.39 | 45/60 |
| Private bridge, resolve image tag | 104.08 | 92.98 | 127.81 | 38/60 |
| Four jobs, one local peer each | 50.99 | 51.56 | 76.36 | 60/60 |
| Four jobs, one bridge each | 156.05 | 146.93 | 168.80 | 0/60 |
| Real Docker run and removal | 408.09 | 401.91 | 450.04 | 0/60 |

**4/5** of the task cases originally above 100 ms met the median target. Including three full Docker controls gives **4/8** at the median and **0/8** at p95. The fifth qualifying task was an echo with an on-demand bridge. Its median dropped from 100.23 to 84.99 ms. The local HTTP task was already fast in the first implementation, so it was ineligible. The latest warm results do not isolate an effect of read-ahead, which runs only during reactivation.

Two new profiles each ran two warmups and 30 measured rounds of all 19 cases. The [1,222 raw rows](samples.csv) include 1,140 measured calls and groups. Their orders match the corresponding [earlier measurements](../2026-12-15-peer/README.md#how-to-read-the-measurements). Each response and exit status was checked. The [summary](summary.csv) includes unconnected commands, cold network allocation controls and intervals. The [agent phase study](../2026-12-15-peer/README.md#what-the-agent-waits-for) shows how the earlier change overlaps bridge deletion and runtime cleanup once process exit and cgroup emptiness are both confirmed.

## Checking a saved image

The agent checks Docker's local image identity before reusing a saved filesystem. A single worker walks directories in reverse order and asks Linux to read up to the first MiB of each nonempty regular file. It respects the 8,192-entry and 64 MiB limits. A separate ordered pass still reads all content and computes the original SHA-256 digest. The hint cannot authorize a task. The [implementation](../../../crates/wisp-agent/src/linux/fast/cache/retained.rs) waits for the helper before releasing the cache lock. No warmup was moved into startup.

We compared two builds in the order **previous, new, new, previous**, each in a fresh installation. Each installation reopened its own disk 11 times. Round zero was a warmup. We verified that the saved image directory and digest stayed the same and that files written in a task did not survive it. [All 44 cycles](recheck-samples.csv) include clean shutdown, engine reopen through the first `ps` response, `task prepare` and the first prepared command.

| Stage, ms | Before median | New median | New p95 | New under 100 |
|---|---:|---:|---:|---:|
| Clean stop | 316.67 | 331.15 | 377.53 | 0/20 |
| Reopen through first response | 1,308.07 | 1,257.35 | 1,398.21 | 0/20 |
| Check saved image and prepare | 125.47 | 87.67 | 100.72 | 18/20 |
| First task after preparation | 53.36 | 51.12 | 66.78 | 20/20 |
| Prepare plus first task | 179.40 | 140.02 | 155.29 | 0/20 |
| Reopen, prepare and first task | 1,487.26 | 1,388.28 | 1,542.94 | 0/20 |

The two new installations had median preparation times of 86.56 and 89.45 ms. The pooled median interval was 83.85–93.68 ms. **18/20** calls finished under 100 ms, up from **0/20**. The p95 still missed by 0.72 ms. The combined rows add timed stages within each cycle before taking a median. The checks between stages are outside those sums. [Stage statistics](recheck-summary.csv) and [resource samples](recheck-resources.csv) are available.

The separate `prepare-after-restart` row in [the main scores](score.csv) took **76.32 ms** at the median across 20 other calls. Those profiles ran the service, binary I/O and layer-build workloads first. Their 22 [reopens](additional-startup.csv), including two warmups, are independent of this comparison.

### Why use read-ahead?

[Exploratory results](../2026-12-15-peer/read-experiments.csv) cover 84 additional reopens. In one experiment, reading metadata first changed the subsequent preparation median from 110.97 to 68.56 ms. Reading file data too brought it to 34.19 ms. The preliminary reads took their own time, so neither result represents end-to-end performance. We then timed variants of the digest calculation on the saved tree. The reverse walk with hints took 81.80 ms against 119.46 ms for serial verification in the same experiment. All 63 diagnostic digests, including warmups, matched. Only the complete calls on the uninstrumented builds above count toward the goal.

## What startup and memory cost

In the two [HTTP profiles](startup.csv), first installation through `ps` took 5.83 and 8.50 seconds. WSL was already running for the first installation. Reopening the disk took 1.31 and 1.39 seconds. The [local Alpine imports](preparation.csv) took 558 and 580 ms. Preparing the four task slots in an empty cache took 522 and 608 ms. The warm timings exclude these one-time costs. See also [shutdown times](shutdown.csv), [primary startup](primary-startup.csv) and [the other startup records](additional-startup.csv).

Linux agent resident memory after 3,200 jobs fell from **22,704 KiB** with the [earlier allocator](../2026-12-15-peer/README.md#agent-memory) to **3,032 KiB** on this release. Four jobs ran together for 800 groups in each run. The same agent stayed alive throughout each run. Its [new measurements](memory.csv) varied from 3,032 to 3,044 KiB after warmup. That **86.6% reduction** applies only to the Linux agent.

The Wisp cgroup counts the engine, workers and charged page cache together. Peak usage was 265.1 MiB in the [peer checks](resources.csv), 277.6 MiB in the [primary suite](primary-resources.csv) and 911.6 MiB in the [other workloads](additional-resources.csv). Each profile had a 2 GiB limit and recorded zero OOM kills. Across both peer profiles, the serial and parallel blocks consumed 91.23 guest CPU seconds, 1.53 for the Windows daemon, 0.69 for its client and 15.53 for PowerShell. The CPU counters include work done during validation and warmup.

## Failure and persistence checks

- **Cache integrity.** Modifying the retained tree, corrupting the manifest and hiding the manifest each forced [recovery by import](cache-recovery.csv). Every recovered image then ran the checked command. The first preparation after a clean stop must pass the complete digest check.
- **Access and cleanup.** We checked the offline policy, routing, a missing command, output limits and a ten-second timeout. New requests worked after each failure. Network handles returned to zero after pruning in [the two timed profiles](states.csv) and [the separate failure checks](checks.csv). Four [stale prepared requests](stale-handles.json) returned status 125 after pruning, restarting, interrupting and upgrading.
- **Persistent data.** A named-volume write used `dd conv=fsync`. We verified its contents through a read-only mount after normal restart, after interruption during a live HTTP request and after an in-place upgrade of a disposable previous Fast profile. The interrupted request failed. The daemon recovered automatically. The upgrade kept the same WSL registration, image and service identities. Both network modes worked again after fresh preparation. These [recovery checks](recovery.json) cover guest interruption on one PC. Physical power loss was outside the experiment.

## Reproducing the measurements

The [artifact hashes](artifacts.csv) identify the exact x64 archives, disk templates, clients, tools and Alpine 3.25.0 fixture. Of 1,221 guest manifest entries [only two changed](changed.csv) from the build immediately before read-ahead. Those were the Linux agent and the guest release marker. Host executables and the shim were identical. The Windows 11 host used WSL 3.0.5.0, PowerShell 7.6.11 and local builds based on `23a020a`. Each profile used its own persistent ext4 disk with ordered data, barriers and active fast commits. No Docker or containerd store used tmpfs.

The median averages the two central values. The p95 is the nearest-rank observation. Nominal 95% median intervals use sorted ranks 6 and 15 for 20 calls and 22 and 39 for 60. Comparisons use unrounded values, retain outliers and exclude rounds numbered zero or below. Only two independently installed profiles contributed to each group. Calls on the same machine can be correlated. [Compiler samples](compilers.csv) check Windows process counts at round boundaries. Other host activity can still affect timings.

For the 19 warm cases and the memory check, follow the [repeat instructions](../2026-12-15-peer/README.md#repeat-the-comparison). The two workload orders use seeds `73267` and `73268`. For a restart measurement, use a dedicated [Fast disk](../../fast.md#persistent-fast-disk) with local Alpine, no containers and no other task images. Use its directory below. Start it in this PowerShell session before running the script. [Measure-ImageReopen.ps1](Measure-ImageReopen.ps1) stops and reopens only that profile once per round and once for warmup. It leaves the last session open.

```powershell
$disk = Join-Path $env:LOCALAPPDATA 'Wisp-Fast-Disk'
$rows = & .\docs\benchmarks\2026-12-15-recheck\Measure-ImageReopen.ps1 -ProfileDirectory $disk -Rounds 10
$rows | Where-Object Round -gt 0 | Format-Table
```
