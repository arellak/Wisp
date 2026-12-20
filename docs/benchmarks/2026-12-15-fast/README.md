# Wisp Fast on Windows and WSL 2

15 December 2026 · x64 · Wisp 0.2.0 · Offline Fast distro 0.3.0

The threshold is a **warm end-to-end median below 100 ms**. Only workloads whose original Wisp median exceeded 100 ms qualify. The 15 primary operations are included in the wider set of 34. Cold starts, bytes per second, client startup, shortcuts and short tasks stay separate.

## Results against the 100 ms goal

| Profile | Primary median | Primary p95 | All medians | All p95 | All median intervals wholly below 100 ms |
|---|---:|---:|---:|---:|---:|
| Previous Fast on disk | 10/15 | 9/15 | 15/34 | 14/27 | 15/34 |
| Updated Fast on disk | 12/15 | 10/15 | 19/34 | 17/34 | 19/34 |
| Updated Fast with 832 MiB disposable storage | 13/15 | 13/15 | 24/34 | 24/34 | 24/34 |

Each updated series has 20–32 timed observations. We report p95 only for series with at least 20 measurements, which leaves seven previous Fast workloads without a p95. Each operation has the same weight. [All timings](samples.csv) include warmups and controls. [Scores](score.csv) include 95% median intervals, numbers of individual calls under 100 ms and elapsed time changes.

**Storage choice matters.** Disk is the default. The separate temporary profile uses two private tmpfs mounts with a combined 832 MiB ceiling under the same 2 GiB engine memory limit. Stopping that profile loses its containers, named volumes, images, and build cache. Its results cannot be taken as disk-backed performance.

### Which changes helped most

- On disk, a 4 MiB PowerShell byte-array round trip through exec fell from **594.53 to 40.78 ms**. Binary replies avoid base64 conversion and per-byte parameter validation. Noninteractive terminal exec fell from **151.17 to 18.65 ms** by using the resident client.
- On temporary storage, a full no-network echo including container removal took **85.01 ms** at the median and 97.08 ms at p95. 31 of 32 calls finished under the threshold. Bridge setup and teardown keep the default network case over 100 ms.
- Where all inputs are local, the three-step archive build with `--no-cache --network none` took **86.91 ms** on temporary storage (p95 91.50 ms, 20/20 under 100 ms) and 585.96 ms on disk (p95 689.68 ms). This variant is excluded from the score because it turns off build networking.

## Primary operations in milliseconds

| Warm operation | Original Wisp | Previous Fast | Disk median | Disk p95 | Under 100 | Temporary median | Temporary p95 | Under 100 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| List containers | 124.56 | 2.07 | 1.75 | 2.43 | 32/32 | 1.76 | 2.69 | 32/32 |
| List images | 121.17 | 2.50 | 2.29 | 3.05 | 32/32 | 2.11 | 2.99 | 32/32 |
| List networks | 122.61 | 2.37 | 2.17 | 3.39 | 32/32 | 2.11 | 2.72 | 32/32 |
| List volumes | 121.78 | 2.24 | 2.07 | 2.82 | 32/32 | 1.87 | 2.38 | 32/32 |
| Inspect local image | 125.29 | 2.68 | 2.46 | 3.64 | 32/32 | 2.36 | 3.30 | 32/32 |
| Create with init, no network | 200.20 | 83.78 | 73.62 | 88.11 | 32/32 | 7.66 | 9.41 | 32/32 |
| Start | 357.82 | 103.74 | 92.25 | 104.00 | 28/32 | 38.59 | 41.85 | 32/32 |
| Exec echo | 233.97 | 19.09 | 18.13 | 22.65 | 32/32 | 18.05 | 20.36 | 32/32 |
| Stop, two-second timeout | 245.61 | 102.30 | 80.53 | 106.14 | 29/32 | 38.80 | 45.32 | 32/32 |
| Remove | 144.14 | 15.96 | 14.39 | 18.88 | 32/32 | 4.11 | 5.28 | 32/32 |
| Run echo and remove, no network | 514.96 | 291.89 | 246.46 | 283.21 | 0/32 | 85.01 | 97.08 | 31/32 |
| Four concurrent execs, one container | 303.23 | 23.00 | 26.82 | 30.32 | 24/24 | 26.29 | 30.53 | 24/24 |
| Run true and remove, default bridge | 718.46 | 496.22 | 450.31 | 614.75 | 0/32 | 262.41 | 288.74 | 0/32 |
| Exec true in a running container | 221.65 | 20.56 | 20.60 | 23.31 | 32/32 | 19.85 | 24.34 | 32/32 |
| Uncached three-step image build | 2,296.36 | 1,580.10 | 1,186.85 | 1,243.69 | 0/20 | 631.99 | 699.91 | 0/20 |

The Fast client uses one resident Rust process per owning PowerShell session. The timings include request serialization and the complete response. Lists use compact tables. The uncached build includes creating the tar archive, submitting the build, and the tagged image export. The three output files were read after each build. The default-bridge case keeps its full network lifecycle. Each full run waits for Docker removal.

## Additional operations in milliseconds

| Warm operation | Original Wisp | Previous Fast | Disk median | Disk p95 | Under 100 | Temporary median | Temporary p95 | Under 100 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Inspect container runtime | 132.14 | 2.13 | 2.10 | 2.62 | 32/32 | 2.03 | 2.53 | 32/32 |
| Run bridge echo with pull disabled | 726.39 | 477.39 | 445.42 | 487.63 | 0/32 | 266.17 | 301.87 | 0/32 |
| Run true without networking | 525.53 | 285.08 | 256.28 | 423.48 | 0/32 | 84.04 | 96.80 | 32/32 |
| Four short containers, no network | 694.27 | 431.17 | 816.96 | 873.60 | 0/24 | 105.09 | 147.98 | 6/24 |
| List five running containers | 142.73 | 3.07 | 2.98 | 3.56 | 32/32 | 3.01 | 4.01 | 32/32 |
| Five memory samples | 2,208.87 | 12.29 | 11.65 | 16.26 | 32/32 | 13.02 | 18.25 | 32/32 |
| Pause | 184.48 | 19.43 | 18.06 | 36.42 | 32/32 | 7.19 | 9.98 | 32/32 |
| Unpause | 169.16 | 16.41 | 16.09 | 31.11 | 32/32 | 6.90 | 8.34 | 32/32 |
| Restart | 492.97 | 178.42 | 154.78 | 183.10 | 0/32 | 75.65 | 83.88 | 32/32 |
| Exec hash and file workload | 2,550.39 | 2,122.19 | 2,164.42 | 2,273.44 | 0/20 | 2,063.78 | 2,170.28 | 0/20 |
| TTY exec, no stdin | 214.13 | 151.17 | 18.65 | 21.04 | 20/20 | 18.05 | 20.97 | 20/20 |
| Compose up via Docker | 1,935.22 | 1,576.95 | 1,537.60 | 1,587.41 | 0/20 | 1,242.65 | 1,328.68 | 0/20 |
| Compose exec via Docker | 375.47 | 304.51 | 297.35 | 318.31 | 0/20 | 297.01 | 308.71 | 0/20 |
| Compose down via Docker | 955.07 | 936.69 | 875.92 | 948.35 | 0/20 | 795.11 | 895.04 | 0/20 |
| New 64 MiB layer | 7,839.50 | 7,437.56 | 6,871.10 | 7,032.78 | 0/20 | 6,065.63 | 6,445.05 | 0/20 |
| Identical inputs | 989.61 | 175.18 | 167.92 | 195.42 | 0/20 | 20.92 | 36.34 | 20/20 |
| Late payload edit | 1,331.53 | 664.97 | 524.36 | 553.33 | 0/20 | 67.55 | 97.87 | 19/20 |
| 4 MiB exec, in memory | 250.72 | 594.53 | 40.78 | 49.00 | 20/20 | 38.19 | 42.04 | 20/20 |
| 4 MiB run, in memory | 570.54 | 880.13 | 308.05 | 404.03 | 0/20 | 130.21 | 144.76 | 0/20 |

The previous TTY result used the official Docker client. This build handles noninteractive `exec -t` directly and verifies that the process received a real terminal. The Compose rows still use the official plugin. The in-memory binary transfer uses actual PowerShell byte arrays in both Fast versions.

## Cross-checks on fresh profiles

The primary comparison uses the same paired Docker and Fast design as the previous study. We also ran Fast without alternating CLI calls on fresh profiles. The table below shows those 24-cycle runs compared with the separate 32-cycle block. The old executable, matching daemon, WSL image and shell module were preserved before the build.

| Lifecycle | Prior rerun | Disk repeat | Disk paired | Disk paired median interval | Temporary repeat | Temporary paired | Temporary paired median interval |
|---|---:|---:|---:|---:|---:|---:|---:|
| Create with init, no network | 75.76 | 76.14 | 73.62 | 72.56–77.65 | 7.69 | 7.66 | 7.34–7.84 |
| Start | 94.77 | 95.85 | 92.25 | 91.01–95.91 | 39.03 | 38.59 | 37.67–39.44 |
| Exec echo | 18.70 | 18.69 | 18.13 | 17.66–18.91 | 17.92 | 18.05 | 17.30–19.02 |
| Stop, two-second timeout | 99.50 | 80.78 | 80.53 | 76.62–82.69 | 38.32 | 38.80 | 37.06–40.43 |
| Remove | 14.63 | 14.44 | 14.39 | 13.91–15.10 | 4.15 | 4.11 | 3.95–4.41 |
| Run echo and remove, no network | 274.35 | 254.03 | 246.46 | 242.49–253.57 | 84.82 | 85.01 | 82.48–86.79 |
| Run bridge echo with pull disabled | 469.88 | 442.49 | 445.42 | 431.53–457.94 | 265.90 | 266.17 | 254.59–275.05 |

The previous build also started containers in under 100 ms in the repeat. This makes the change in start time hard to distinguish from machine load. The stop improvement appears in both comparisons. The live supervisor had an open memory.events descriptor for the correct container. We did not induce an out-of-memory event.

| Same Alpine true command | Bridge ms | No network ms | Paired difference ms | Bridge slower |
|---|---:|---:|---:|---:|
| Disk | 450.31 | 256.28 | 196.16 | 32/32 |
| Temporary | 262.41 | 84.04 | 178.14 | 32/32 |

Each pair runs both network settings. The order changes over the series. The difference includes all network and cleanup work through container removal.

### Parallel runs on disk

| Batch of four | Previous, fresh | New, fresh | New, after other workloads |
|---|---:|---:|---:|
| Exec | 26.24 | 25.71 | 28.65 |
| Run without network | 395.47 | 386.69 | 816.96 |
| Run on bridge | 871.19 | 868.65 | 1,203.30 |

Each column uses 24 exec batches, 24 offline batches and 10 bridge batches. In the long disk series both clients slowed down during the last five network pairs. The four-container workload immediately afterward took 817 ms at the median. On separate fresh profiles it took 387 ms on the update and 395 ms on the saved build. Profile history and external load were not independently controlled. The original observation stays in the score and no timing was discarded.

The slowdown affected both clients. With networking disabled, the Fast median for a single true run rose from 253 ms in the first 27 rounds to 398 ms in the final five. The official client went from 366 to 528 ms. The split was chosen after seeing the change. It is a diagnostic only.

| Four offline runs, ms | Before first shim connection | First connection through last task deletion | After last task deletion |
|---|---:|---:|---:|
| Previous, fresh disk | 155.38 | 153.84 | 82.92 |
| Updated, fresh disk | 158.79 | 152.37 | 81.86 |
| Updated, after other disk workloads | 296.13 | 337.89 | 185.70 |
| Updated, temporary | 25.24 | 68.44 | 13.30 |

These [approximate intervals](timeline.csv) use the times logged by wispd for the first shim connection and the last containerd task deletion. We reconstructed the start by subtracting the measured duration from the time of writing the result. All 96 batches had four connections and four deletions in the corresponding window. Log forwarding and result validation can shift the boundaries. The three medians are independent and need not sum to the full median.

All three intervals grew on the slow disk profile. Over its last 12 parallel cycles, guest CPU time was 9.43 seconds, compared with 8.48 on fresh disk. Each cycle includes a four-exec batch and validation as well as four runs. The resident Windows client used about 0.06 CPU seconds in both blocks. The data do not isolate disk latency, WSL scheduling or another shared cause.

### Data transfer and terminal handling

| 20 calls per sample set | Previous rerun | New disk | New temporary |
|---|---:|---:|---:|
| Exec, 4 MiB bytes | 552.16 | 40.78 | 38.19 |
| Run, 4 MiB bytes | 868.79 | 308.05 | 130.21 |
| Exec, 4 MiB files | 43.74 | 38.44 | 37.69 |
| Run, 4 MiB files | 367.20 | 306.84 | 129.69 |
| TTY exec | 144.13 | 18.65 | 18.05 |

Each 4 MiB output was checked by byte count and SHA-256. Separate checks used binary stdin containing NUL, newline and 0xff and a process writing to stderr before exiting with 23. TTY output was checked for the merged stream, real terminal descriptors and the same status. [Storage checks](reopen.csv) cover the default store, a temporary store and a disposable copy upgraded from the old version.

### Build and transfer controls

BuildKit uses the [Moby 29 executor setting](https://github.com/moby/moby/blob/docker-v29.10.2/daemon/internal/builder-next/executor_linux.go#L50-L84) with the bundled crun for these profiles. Both the daemon environment and the local export are checked. The default network is kept for the scored three-step build. The explicit offline build below changes the network and has its own row.

| Operation | n each | Disk median | Disk p95 | Temporary median | Temporary p95 |
|---|---:|---:|---:|---:|---:|
| Three steps via Buildx | 20 | 1,675.58 | 1,739.00 | 1,114.28 | 1,277.55 |
| Three steps via archive | 20 | 1,186.85 | 1,243.69 | 631.99 | 699.91 |
| Three steps via archive, --network none | 20 | 585.96 | 689.68 | 86.91 | 91.50 |
| Official CLI TTY exec | 20 | 141.44 | 186.16 | 134.81 | 152.35 |
| Compose label shortcut | 20 | 22.18 | 27.72 | 22.43 | 24.39 |
| Hash time inside guest | 20 | 1,910.00 | 2,050.00 | 1,870.00 | 1,970.00 |
| File work inside guest | 20 | 185.00 | 220.00 | 160.00 | 190.00 |
| Cold task after prune | 8 | 580.02 | — | 462.57 | — |
| Task preparation | 8 | 539.52 | — | 434.31 | — |
| Task by tag after preparation | 32 | 34.35 | 42.30 | 34.26 | 40.07 |
| Task by prepared digest | 32 | 34.15 | 42.02 | 31.06 | 38.55 |
| Four concurrent prepared tasks | 32 | 46.27 | 64.86 | 44.14 | 61.48 |

The hash and file timers measure the payload inside the guest, using the guest uptime clock. The full command also includes cleanup. The shortcut locates one running Compose service from labels and skips Compose configuration processing. Prepared tasks use their own isolated process and filesystem without a Docker container object. Those semantics differ from the full commands.

On disk, the label shortcut took **22.18 ms**, compared with **297.35 ms** through Compose. A prepared short task took **34.15 ms**. Use these paths only when their restrictions fit the job. See the [Fast client guide](../../fast.md#choosing-the-client-path) for the commands.

### Workload details

- The query order rotates. The saved commands list containers, images, networks and volumes and inspect the local image. Lifecycle pairs use `create --network none --init alpine:latest sleep 60`, start, exec echo, `stop -t 2` and remove. The echo runs use `--rm --pull=never`. The bridge and network-disabled true runs both use `--rm`. The empty container list is checked between cycles.
- The concurrency measurement runs four distinct echo commands against one long-lived container and checks all four responses. In the raw data, `parallel-checked` names the paired exec block used in the score and `parallel-exec` names the additional Fast-only control. A separate batch starts and removes four containers, with no network. The concurrent bridge throughput control uses four independent `true` containers.
- The service set runs five initialized Alpine containers with 192 MiB limits and no network. It verifies all five IDs, one-shot memory statistics, state transitions and process restart times. The payload hashes 192 MiB of zeros, then writes, reads, hashes and removes 1,024 files of 4 KiB each on a named volume. Both digests are checked against independent host calculations.
- Compose starts three initialized Alpine services with `up --detach --pull never --wait`. A writer and reader share one volume. The timed read uses `exec -T` and verifies the writer’s message. A third service checks DNS before `down --volumes --timeout 3`.
- Binary input repeats bytes 0 through 255. Both exec and run invoke `cat` with stdin attached. The file and byte-array variants alternate. The terminal runs `test -t 1 && echo ok` under `exec -t`. Verification of returned data happens after the timed call.
- The uncached build starts from the same Alpine image and writes one file in each of three RUN steps. The cache study runs with `--network none` and changes a Dockerfile instruction for each fresh layer. It warms up with 1 MiB, then measures a 64 MiB layer followed by identical input and by a two-byte payload changing from `v1` to `v2`. Each built tag is read back in a new container. Warmups and inner timers remain in the data.

The layer benchmark pools four measured rounds from each of five new profiles per mode to keep the temporary store within its limit. Each build includes a fresh archive. Service workloads, Compose and the build with networking disabled pool two profiles per mode. The service runs supplied 24 and 8 cycles, including 12 and 8 hash workloads. Each Compose or network-disabled build profile supplied 10 measured rounds.

### Throughput including container creation and removal

| Operation | Units | n each | Original Wisp | Previous Fast | Disk | Temporary |
|---|---:|---:|---:|---:|---:|---:|
| 16 MiB stdout | MiB/s | 8 | 14.04 | 22.95 | 24.07 | 32.32 |
| 16 MiB stdin | MiB/s | 8 | 17.55 | 26.72 | 27.05 | 41.36 |
| 200 MB stdout | MB/s | 5 | 73.54 | 69.83 | 69.78 | 75.43 |
| 32 MiB volume write | MiB/s | 8 | 41.00 | 59.90 | 68.35 | 100.10 |
| 32 MiB volume read | MiB/s | 8 | 43.29 | 64.16 | 73.24 | 105.97 |
| 32 MiB bind write | MiB/s | 8 | 26.56 | 34.72 | 41.11 | 52.69 |
| 32 MiB bind read | MiB/s | 8 | 28.36 | 41.53 | 46.75 | 62.12 |
| Four concurrent default-network runs | containers/s | 10 | 3.39 | 4.25 | 3.32 | 5.78 |

The 200 MB transfer is exactly 200,000,000 bytes. MiB uses powers of 1024. The small transfers use 16 MiB. The storage workload writes 32 MiB with fsync, verifies size and then reads it. A temporary volume has no on-disk durability, even with fsync. Both Windows binds target the same host drive.

## Engine startup and resource use

| Profile | New profile n | New median ms | Reuse n | Reuse median ms | Import median ms | First run median ms | Peak guest MiB | Peak daemon MiB | Peak client MiB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Disk | 9 | 8,019.13 | 10 | 1,662.57 | 686.55 | 357.83 | 506.24 | 25.44 | 19.08 |
| Temporary | 9 | 7,915.31 | 10 | 1,423.33 | 530.72 | 171.53 | 502.00 | 25.70 | 19.35 |

The first start includes installing the profile into an already running WSL VM. The startup timer ends when the first list command completes. Existing WSL VM state is recorded separately in [starts.csv](starts.csv). The 2 GiB engine memory limit applies to reused profiles during measurements. Peaks are the maximum reported cgroup memory and Windows process working sets. They are sampled across blocks and include cached data.

The official `docker --version` startup control took **116.61 ms** for the disk series and **112.15 ms** for the temporary series. The control launches a fresh process and does not contact the engine.

CPU seconds for equivalent blocks include warmups, controls and validation. Docker CLI and plugin CPU are outside the three Windows processes shown. Guest CPU includes application work, engine and runtime processes.

| Block | Guest disk | Daemon disk | Client disk | Shell disk | Guest temporary | Daemon temporary | Client temporary | Shell temporary |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| core | 76.09 | 2.47 | 0.41 | 12.05 | 58.42 | 2.66 | 0.41 | 11.98 |
| binary | 20.01 | 1.34 | 1.25 | 3.72 | 16.40 | 1.36 | 1.41 | 3.64 |
| services | 59.79 | 0.31 | 0.16 | 1.92 | 57.09 | 0.36 | 0.19 | 5.88 |
| builds | 48.93 | 0.81 | 0.05 | 5.42 | 41.26 | 0.72 | 0.06 | 5.89 |
| compose | 23.36 | 0.97 | 0.05 | 1.75 | 19.90 | 0.95 | 0.09 | 2.48 |
| io | 90.17 | 7.08 | 3.31 | 1.08 | 85.63 | 7.09 | 3.56 | 0.98 |
| layers | 206.73 | 0.88 | 0.25 | 6.53 | 196.47 | 0.52 | 0.38 | 7.38 |

## Method and limitations

- This is one Windows 11 build 26300 x64 machine with 12 logical processors, about 32 GiB of RAM, WSL 3.0.5.0 and PowerShell 7.6.11. The programs are on G and the fresh profiles, Windows binds and build contexts are on C. The [artifact hashes](versions.csv) identify this local build. The base is 23a020a with pending changes. No installer was made.
- Moby and Windows Docker CLI 29.10.2, Wisp 0.2.0, Fast distro 0.3.0, crun 1.31, nftables, overlay2, local Alpine 3.25.0 and the Wisp shim. All benchmarks use disposable homes with unique endpoints and a private network namespace. The engine is offline and the same pinned fixture is imported under alpine:latest for each profile.
- Only rounds numbered 1 and above enter the score. Zero and negative rounds are warmups. We retain all measured samples, use the mean of the two middle readings for even-size medians and the nearest-rank p95 for n ≥ 20. Median intervals use binomial order statistics at nominal 95% coverage under independent samples. Adjacent runs and system load limit how far those intervals generalize. The old and new builds ran at different times.
- Commands contributing to the primary table were paired with the official Docker CLI against the same profile. The ordering alternates. The four concurrent execs must return four expected outputs. No estimate of process startup cost is subtracted. External load and filesystem differences can move close results across the threshold.
- We recorded 5,103 timings including warmups, payload breakdowns and controls. Background compiler processes were present during 19 of 278 resource snapshots. No cgroup OOM kill was recorded. No deliberate out-of-memory load was generated. These are benchmark checks. The separate Rust test suites were not run.
- [Earlier medians and previous Fast data](baseline.csv) identify each reference workload. The original cases include [list and inspection results](../commands.csv), [the December 13 lifecycle study](../2026-12-13/operations.csv), the December 14 local runs for true, uncached builds and transfer rates, and the stock side of [the runtime comparison](https://github.com/arellak/Wisp/issues/306). [Previous artifact hashes](previous-versions.csv) identify the original Fast build.
- [Raw timings](samples.csv), [summary by block](summary.csv), [resource observations](resources.csv), [engine starts](starts.csv), [stops](stops.csv), [fixture setup](setup.csv), [transport](transport.csv), [free space between layer rounds](space.csv) and [storage verification](reopen.csv) accompany the [scorecard](score.csv).

Launch instructions, limitations and the storage warning are in the [Fast guide](../../fast.md#starting-a-profile).
