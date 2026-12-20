# Wisp Fast on persistent WSL storage

15 December 2026 · x64 · Wisp 0.2.0 · Offline Fast distro 0.3.0

[Explore the timings](index.html) · [Start the new profile](../../fast.md#persistent-fast-disk) · [Download all samples](samples.csv)

## How many operations finished below 100 ms?

| Eligible operations | Previous median | Previous p95 | Previous interval | Updated median | Updated p95 | Updated interval |
|---|---:|---:|---:|---:|---:|---:|
| Primary | 12/15 | 11/15 | 11/15 | 12/15 | 11/15 | 12/15 |
| Broader suite | 19/34 | 18/34 | 18/34 | 19/34 | 18/34 | 19/34 |
| Added operations | 0/10 | 0/10 | 0/10 | 7/10 | 6/10 | 7/10 |

The primary 15 are part of the wider 34. Both sets use the [original Wisp medians](../2026-12-15-fast/score.csv) to select only workloads above 100 ms. The added operations have a separate score and qualify only if the previous Fast build exceeded 100 ms on this run. Each operation gets one vote. The interval column uses the upper end of a nominal 95% interval for its median. Every row uses persistent storage.

Of the 34 original workloads, **15 still took over 100 ms on the previous Fast build**. Thirteen had lower medians on the update, including both repetitions of each. All 15 remained above 100 ms. Ten improved enough that their two median intervals did not overlap. The seven newly measured operations that reached the target use the resident client for Docker commands that previously launched a separate process.

- Creating a labeled local volume fell from **121 to 6 ms**. Creating a bridge went from **154 to 43 ms**, attaching a container from **208 to 85 ms** and removing the bridge from **195 to 75 ms**. Disconnect fell from 224 to 124 ms. All nine additional network and volume operations were faster. Seven met the median target and six met it at p95.
- The median time to prepare a small image after a clean restart dropped from **673 to 121 ms**. The private root is checked again after every restart.
- For a full echo run and removal the median fell from 248 to 212 ms with no network and from 453 to 407 ms with a bridge. A start by itself took 83 ms. Eighteen of the 20 starts met the goal, with p95 at 100.33 ms. The cutoff uses the unrounded timing.
- Build changes were smaller. The three-step build was 3.5% faster. The median for a cache hit fell by 4 ms and its p95 rose from 185 to 226 ms. Fresh layers and late edits had 2.7% and 2.6% higher medians. These differences are small relative to the spread of the samples.
- The application workload spent a median of 1,910 ms inside the guest hashing data alone. Its end-to-end median of 2,143 ms mostly reflects that work.

## What changed

- **Storage.** A new `-FastDisk` profile imports a checked, dynamic 128 GiB VHDX with 1 MiB virtual disk blocks and [ext4 fast commits](https://docs.kernel.org/filesystems/ext4/journal.html). The existing profiles keep their layout. The [WSL import](https://learn.microsoft.com/en-us/windows/wsl/basic-commands#import-a-distribution) copies the template for each profile. The disk can retain allocated space after guest deletions. The journal, ordered data and write barriers are active. Docker and containerd keep their usual data directories, synchronization and recovery semantics.
- **Docker commands.** The resident client handles supported bridge, network attachment and volume operations directly. The same daemon still creates and removes actual containers and interfaces. Supported PowerShell Compose commands launch the bundled official plugin directly with the profile's endpoint and configuration. More complex commands go through the official Docker CLI.
- **Short tasks.** A clean shutdown can retain up to two bounded immutable unpacked image roots on disk. A new session must resolve the image again and recheck the tree before reuse. Prepared handles, writable layers and running processes expire. [Task semantics](../../fast.md#short-offline-tasks) are separate from Docker container semantics.

## Primary operations

Times are in milliseconds. “Under 100 ms” counts individual updated calls. Time saved is the percentage change in the median relative to the previous Fast build. Negative values mean slower completion. The [score table](score.csv) includes both p95s, intervals, per-profile medians and sample counts.

| Warm workload | Previous ms | Updated ms | Updated p95 | Under 100 ms | Time saved |
|---|---:|---:|---:|---:|---:|
| List containers | 1.66 | 1.69 | 2.16 | 20/20 | -1.8% |
| List images | 2.10 | 2.04 | 2.41 | 20/20 | 2.7% |
| List networks | 2.16 | 2.14 | 2.45 | 20/20 | 0.8% |
| List volumes | 1.94 | 1.85 | 2.47 | 20/20 | 4.7% |
| Inspect local image | 2.41 | 2.25 | 2.71 | 20/20 | 6.6% |
| Create with init, no network | 75.41 | 47.75 | 56.38 | 20/20 | 36.7% |
| Start | 95.58 | 83.38 | 100.33 | 18/20 | 12.8% |
| Exec echo | 18.81 | 18.81 | 20.91 | 20/20 | ≈ 0% |
| Stop, two-second timeout | 79.15 | 72.94 | 84.76 | 20/20 | 7.8% |
| Remove | 14.15 | 12.73 | 14.41 | 20/20 | 10.0% |
| Run echo and remove, no network | 248.08 | 211.56 | 260.03 | 0/20 | 14.7% |
| Four execs in parallel | 26.20 | 27.29 | 31.17 | 20/20 | -4.2% |
| Run true and remove, default bridge | 444.01 | 401.77 | 438.66 | 0/20 | 9.5% |
| Exec true | 20.42 | 20.71 | 24.83 | 20/20 | -1.4% |
| Uncached three-step build | 1,241.97 | 1,198.41 | 1,277.94 | 0/20 | 3.5% |

## Other operations from the same suite

| Warm workload | Previous ms | Updated ms | Updated p95 | Under 100 ms | Time saved |
|---|---:|---:|---:|---:|---:|
| Inspect container runtime | 1.99 | 2.17 | 2.95 | 20/20 | -9.0% |
| Run echo and remove, bridge | 453.01 | 406.53 | 445.45 | 0/20 | 10.3% |
| Run true and remove, no network | 248.84 | 206.61 | 217.42 | 0/20 | 17.0% |
| Four offline runs in parallel | 398.82 | 321.36 | 467.93 | 0/20 | 19.4% |
| List five running containers | 3.28 | 3.29 | 3.81 | 20/20 | -0.4% |
| Five memory samples | 13.01 | 13.47 | 15.72 | 20/20 | -3.6% |
| Pause | 20.79 | 16.90 | 20.20 | 20/20 | 18.7% |
| Unpause | 16.90 | 14.54 | 22.03 | 20/20 | 14.0% |
| Restart | 167.79 | 153.16 | 167.56 | 0/20 | 8.7% |
| Hash and file workload | 2,183.53 | 2,142.86 | 2,259.38 | 0/20 | 1.9% |
| TTY exec, no stdin | 18.75 | 17.53 | 21.05 | 20/20 | 6.5% |
| Compose up, wait for three services | 1,569.04 | 1,318.36 | 1,345.81 | 0/20 | 16.0% |
| Compose exec, read shared data | 295.27 | 127.26 | 138.09 | 0/20 | 56.9% |
| Compose down, remove volumes | 895.22 | 715.00 | 764.79 | 0/20 | 20.1% |
| Build a new 64 MiB layer | 6,872.53 | 7,060.21 | 7,288.02 | 0/20 | -2.7% |
| Build again with identical inputs | 169.99 | 165.77 | 225.60 | 0/20 | 2.5% |
| Rebuild after a late edit | 537.14 | 551.25 | 605.54 | 0/20 | -2.6% |
| 4 MiB binary round trip via exec | 41.99 | 40.39 | 50.79 | 20/20 | 3.8% |
| 4 MiB binary round trip via run | 307.35 | 268.00 | 286.75 | 0/20 | 12.8% |

The application workload hashes and writes files inside a container. Layer misses generate a new random 64 MiB blob, hash and compress it, copy a payload, then export a usable image. Warm hits repeat identical inputs. Late edits replace the payload. Every result is run and checked by hash outside the timer. The [space readings](layer-space.csv) show available space inside each Linux filesystem after every cycle. The three-step build uses its default network. The separate `build-3-offline` series explicitly disables networking. Binary round trips include the Windows byte arrays and the guest command.

## Additional operations

| Warm workload | Previous ms | Updated ms | Updated p95 | Under 100 ms | Time saved |
|---|---:|---:|---:|---:|---:|
| Create a volume with a generated ID | 110.65 | 5.59 | 10.37 | 20/20 | 95.0% |
| Create a labeled local volume | 120.60 | 6.11 | 8.49 | 20/20 | 94.9% |
| Create with a no-copy volume | 188.36 | 46.96 | 52.55 | 20/20 | 75.1% |
| Create a bridge network | 154.00 | 42.70 | 51.77 | 20/20 | 72.3% |
| Create on a named network | 189.26 | 47.22 | 52.79 | 20/20 | 75.0% |
| Connect a running container | 208.24 | 85.48 | 104.48 | 18/20 | 59.0% |
| Disconnect a running container | 224.34 | 124.15 | 142.41 | 1/20 | 44.7% |
| Remove a bridge network | 195.10 | 74.86 | 94.89 | 20/20 | 61.6% |
| Run in an existing network namespace | 325.91 | 177.45 | 193.69 | 0/20 | 45.6% |
| Prepare an image after restart | 672.64 | 120.51 | 136.65 | 0/20 | 82.1% |

Network operations use ordinary Docker bridge objects. Verification inspects the bridge and endpoint, checks DNS between containers, confirms the reported network namespace in the sharing case and checks removal. A shared namespace has different isolation from a new bridge endpoint. Volume checks cover generated and explicit names, labels and no-copy mounts. The preparation row starts after a clean engine restart, with the old session closed. It includes the request, image lookup, verification and response. New profile installation and engine startup are measured separately.

## Timing the engine with different clients

| Operation | Previous, Docker | Previous, resident | Updated, Docker | Updated, resident |
|---|---:|---:|---:|---:|
| List containers | 119.34 | 1.66 | 119.02 | 1.69 |
| Create with init, no network | 196.84 | 75.41 | 167.35 | 47.75 |
| Start | 215.61 | 95.58 | 207.51 | 83.38 |
| Stop, two-second timeout | 203.90 | 79.15 | 194.12 | 72.94 |
| Remove | 140.62 | 14.15 | 136.12 | 12.73 |
| Exec echo | 150.28 | 18.81 | 149.33 | 18.81 |
| Run echo and remove, no network | 373.48 | 248.08 | 327.35 | 211.56 |
| Run echo and remove, bridge | 567.85 | 453.01 | 541.30 | 406.53 |
| Run true and remove, default bridge | 557.30 | 444.01 | 538.93 | 401.77 |
| Uncached three-step build | 1,711.71 | 1,241.97 | 1,689.27 | 1,198.41 |

Both clients use the same local engine within each column pair. The official build control runs `docker buildx build --load --no-cache`. The resident build goes through the archive API. These figures are medians, in milliseconds. There is no adjustment for the launch of the CLI or its plugins.

| Other timings (ms) | Previous | Updated |
|---|---:|---:|
| Docker CLI version command | 113.33 | 114.33 |
| Three-step build with networking disabled | 583.68 | 567.12 |
| Four bridge runs in parallel | 858.59 | 791.42 |
| Guest hash of 192 MiB | 1,940.00 | 1,910.00 |
| Guest writes and hashes 1,024 small files | 190.00 | 190.00 |
| Offline task after pruning | 559.88 | 538.87 |
| Prepare after pruning | 530.91 | 509.26 |
| Warm task by tag | 35.55 | 33.62 |
| Warm task by prepared ID | 33.85 | 33.71 |
| Four prepared tasks in parallel | 46.03 | 42.65 |

Guest hash and file durations use `/proc/uptime` inside the timed application. They have 10 ms resolution and omit Windows and Docker overhead. Task cache misses use 16 samples per build. Every warm task receives fresh scratch space. A prepared task does not create a Docker container or a bridge endpoint.

## Choosing the disk layout

This separate control kept the **previous** Fast binaries fixed. Each layout used two fresh profiles, with 12 recorded rounds per profile, the same imported Alpine and no Docker CLI interleaving. The table shows medians in milliseconds. The first two layouts use the ordinary WSL filesystem size. The last two use a preformatted 128 GiB disk.

| Disk layout | Create | Start | Stop | Run echo, no network | Run echo, bridge |
|---|---:|---:|---:|---:|---:|
| Fast default | 81.94 | 104.51 | 86.10 | 271.19 | 474.13 |
| WSL ordinary | 75.68 | 97.28 | 78.99 | 265.15 | 452.59 |
| 128 GiB | 57.24 | 94.83 | 84.46 | 238.98 | 436.68 |
| 128 GiB fast commits | 52.90 | 90.64 | 83.13 | 223.65 | 417.67 |

Both 128 GiB disks used the same virtual block size. The change in size and allocation between the first and last rows contributes to the total effect. The final two rows isolate the fast-commit feature more closely. The two fast-commit profiles each reported 602 fast commits during the measured block. Their journals still recorded full commits and the disks still serviced flushes. See the [per-profile counters](layout.csv), [timings](layout-samples.csv) and [summary](layout-summary.csv).

## Separating the client update from the disk change

The following controls add the updated client and agent with the ordinary Fast layout in the middle column. This is the layout an existing ordinary Fast profile keeps. All times are medians in milliseconds, with 20 measured calls per cell across two fresh profiles. The lifecycle controls run without alternating Docker CLI calls, followed by a separate check of the four default bridge phases and a write workload on a running container. The additional network, Compose and preparation rows reuse the matching main samples for the outside columns. The middle column ran separately, so background load can affect small differences.

| Operation | Previous, ordinary | Updated, ordinary | Updated, Fast disk |
|---|---:|---:|---:|
| Create with init, no network | 73.93 | 72.74 | 47.29 |
| Start | 93.49 | 92.39 | 83.70 |
| Exec echo | 18.36 | 17.77 | 18.98 |
| Inspect container runtime | 2.12 | 2.01 | 2.25 |
| Stop, two-second timeout | 81.00 | 75.34 | 75.00 |
| Remove | 14.63 | 13.80 | 12.39 |
| Run echo and remove, no network | 250.63 | 242.85 | 205.26 |
| Run echo and remove, bridge | 454.69 | 433.88 | 400.57 |
| Create, default bridge | 74.58 | 71.24 | 47.81 |
| Start, default bridge | 161.62 | 157.12 | 151.89 |
| Stop, default bridge | 208.28 | 205.92 | 198.95 |
| Remove, default bridge | 14.38 | 14.09 | 12.19 |
| Exec with 24 synchronized records | 146.33 | 152.67 | 130.61 |
| Create a bridge network | 154.00 | 39.71 | 42.70 |
| Connect a running container | 208.24 | 86.22 | 85.48 |
| Disconnect a running container | 224.34 | 124.35 | 124.15 |
| Create on a named network | 189.26 | 72.28 | 47.22 |
| Remove a bridge network | 195.10 | 74.39 | 74.86 |
| Run in an existing network namespace | 325.91 | 210.33 | 177.45 |
| Create a labeled local volume | 120.60 | 8.45 | 6.11 |
| Create with a no-copy volume | 188.36 | 75.53 | 46.96 |
| Create a volume with a generated ID | 110.65 | 6.88 | 5.59 |
| Compose up, wait for three services | 1,569.04 | 1,365.74 | 1,318.36 |
| Compose exec, read shared data | 295.27 | 126.69 | 127.26 |
| Compose down, remove volumes | 895.22 | 704.46 | 715.00 |
| Prepare an image after restart | 672.64 | 125.76 | 120.51 |

The synchronized write workload runs one `exec` in an existing container. It updates 24 short records in a named volume with `dd conv=fsync` on each file. We read all records after each batch and reopen the same volume read-only after removing the writer. Process launch, command execution and synchronization are part of the timing. The [extra samples](controls.csv), [combined control summary](controls-summary.csv), [device counters](controls-devices.csv) and [extra resources](controls-resources.csv) are separate from the score.

Each small-write block includes two warmups plus ten recorded batches, for 288 synchronized file writes per profile. We sampled the [Linux block statistics](https://docs.kernel.org/block/stat.html) and JBD2 counters immediately around this block. These are guest device observations, which can include unrelated work in that profile. They cannot establish physical-media durability.

| Small-write block | Completed guest flushes in profiles 1 and 2 | JBD2 transactions in profiles 1 and 2 |
|---|---:|---:|
| Previous on ordinary disk | 576 and 576 | 288 and 288 |
| Updated on ordinary disk | 576 and 576 | 288 and 288 |
| Updated on Fast disk | 576 and 576 | 1 and 1 |

On the updated Fast disk the default bridge added about 68.19 ms to starting a container and 123.95 ms to stopping it. These are differences between stage medians. A full `run --rm` also includes other work and can overlap phases.

The client and agent update accounts for most of the gain in creating volumes and bridges and preparing a task after restart. On an ordinary disk the update already brought the same seven added operations below 100 ms. For the same updated binaries, using the Fast disk lowered offline container creation from 72.74 to 47.29 ms and a batch of 24 synchronized writes from 152.67 to 130.61 ms. Existing Fast profiles can keep their original data and disk size.

## Persistence and failure checks

- Wrote a random value to a local volume with `dd conv=fsync`. Checked a read-only volume subpath, the refusal of writes, the image, the container, the bridge and the DNS alias before and after reopening. Also checked Docker's default population behavior, no-copy behavior and an alias added with `network connect`.
- Upgraded a throwaway previous Fast installation in place. The same profile retained its image ID and named volume contents. Its Windows bind path still returned the original value. A conflicting storage selection was refused.
- Supplied a wrong VHDX checksum. Wisp refused the input before WSL registration. A valid retry succeeded. Conflicting disk, disposable storage and egress options were also refused.
- Modified an unpacked image, damaged its checkpoint, removed the checkpoint and pruned after restart in separate recovery checks. Affected images were reimported or removed. A new session could not use an old prepared handle before preparation, and the previous task's writable file was absent.
- Retagged an image with different contents and removed the old Docker image. The next session rejected the old ID and returned the new file contents. Two distinct image roots were reused correctly after another restart. An interrupted manifest write forced a fresh export.
- Tried to create an existing bridge and remove an attached bridge. Docker refused both changes, the original endpoint remained attached and the bridge could be removed by its ID prefix after detaching.
- Interrupted only the disposable distro via `wsl.exe --terminate` immediately after a verified, flushed overwrite on a named volume. The engine reopened automatically. The image, network and container retained their IDs. The container was stopped and could be restarted. Its file matched the new value. The uncheckpointed task root was discarded. This checks one WSL interruption. Physical power loss, failing media and arbitrary hardware write-cache behavior remain untested.

The [interruption record](recovery.json), [upgrade record](upgrade.json), [retag check](retag.json) and [disk settings](storage-checks.csv) contain selected results. Each profile was created for these checks and removed afterwards.

## Installation and return to service

| Local profile | First install + ps | Reopen + ps | Image import | First echo | Stop |
|---|---:|---:|---:|---:|---:|
| Previous | 8,465.20 | 1,618.32 | 660.10 | 359.70 | 340.40 |
| Updated | 5,892.95 | 1,322.48 | 584.82 | 335.79 | 333.32 |

These are medians in milliseconds. First install starts with a new directory and includes import into WSL, boot and the first successful list response. Reopen uses the same profile. These are local observations with a WSL VM already detected on 12 of 12 previous starts and 12 of 12 updated starts. The image import and first echo come after the first reopen. Stop includes subsequent restarts for the preparation checks. See [startup and shutdown](startup.csv) and [profile metadata](installation.csv).

## Throughput and resource use

| Transfer | Previous | Updated |
|---|---:|---:|
| 32 MiB to named volume with fsync | 67.01 | 74.28 |
| 32 MiB from named volume | 73.04 | 80.87 |
| 32 MiB to Windows bind with fsync | 38.42 | 42.12 |
| 32 MiB from Windows bind | 45.14 | 49.50 |
| 16 MiB stdin | 26.69 | 29.13 |
| 16 MiB stdout | 23.51 | 25.19 |
| 200 MB stdout (MB/s) | 69.32 | 70.37 |

Rates are medians in MiB/s except for the decimal 200 MB transfer. They include the command and full run lifecycle. Read cases follow writes and can use the filesystem cache. Writes include file synchronization. The 200 MB series has ten measured calls per version. The other transfers have twenty.

| Block | Guest CPU s | Daemon CPU s | Resident client CPU s | PowerShell CPU s |
|---|---:|---:|---:|---:|
| binary (updated) | 19.81 | 1.58 | 1.58 | 2.42 |
| buildoffline (updated) | 8.03 | 0.23 | 0.14 | 0.47 |
| builds (updated) | 49.08 | 0.81 | 0.11 | 0.84 |
| client (updated) | 13.94 | 0.53 | 0.25 | 13.20 |
| compose (updated) | 20.83 | 0.78 | 0.02 | 13.64 |
| core (updated) | 50.22 | 2.19 | 0.22 | 4.44 |
| io (updated) | 188.55 | 14.95 | 7.73 | 1.22 |
| layers (updated) | 204.99 | 0.55 | 0.16 | 2.48 |
| parallel (updated) | 28.18 | 0.66 | 0.20 | 0.55 |
| services (updated) | 57.20 | 0.17 | 0.09 | 1.11 |
| tasks (updated) | 27.05 | 0.12 | 0.08 | 0.88 |
| binary (previous) | 21.81 | 1.72 | 1.67 | 2.66 |
| buildoffline (previous) | 9.65 | 0.20 | 0.03 | 0.95 |
| builds (previous) | 53.42 | 1.05 | 0.14 | 4.83 |
| client (previous) | 17.95 | 1.16 | 0.33 | 13.61 |
| compose (previous) | 23.72 | 1.12 | 0.08 | 11.92 |
| core (previous) | 55.14 | 1.78 | 0.25 | 9.53 |
| io (previous) | 195.87 | 14.98 | 7.53 | 5.47 |
| layers (previous) | 204.01 | 0.62 | 0.39 | 2.81 |
| parallel (previous) | 32.08 | 0.86 | 0.27 | 0.84 |
| services (previous) | 58.52 | 0.27 | 0.14 | 1.16 |
| tasks (previous) | 31.15 | 0.27 | 0.00 | 1.22 |

CPU seconds are differences between the recorded counters bracketing each block, summed across both profiles. They include setup inside each block, warmups, controls and validation. The Windows processes shown exclude external Docker and plugin processes. The restart block changes process identities, so it is excluded here.

Guest memory peak, daemon peak working set and resident client peak working set in MiB were **934.3, 25.5, 19.7** for the previous build and **930.8, 25.5, 19.8** for the update, respectively. Guest usage includes caches. There were no recorded cgroup OOM kills. Compiler or build processes appeared in 6/140 previous and 0/140 updated [resource snapshots](resources.csv).

All six observations with build tools present came from the first previous-build profiles for the network and volume operations, Compose and image preparation after restart. We compared each updated block separately with the second baseline block. For all 13 affected operations, **both** updated block medians were still lower. The same seven cases crossed 100 ms. The full results retain every measured round. Snapshots can miss brief external activity.

## Reproducing and interpreting the comparison

- This was one Windows 11 build 26300 x64 machine with 12 logical processors, about 32 GiB of RAM, WSL 3.0.5.0 and PowerShell 7.6.11. Binaries were on G. All measured profile disks, binds and build contexts were on C. The [artifact hashes](artifacts.csv) identify the local builds on base `23a020a` with pending changes. No installer was made.
- The previous artifact is the disk build saved in [the earlier study](../2026-12-15-fast/README.md). It was measured again here. The updated artifact uses `-FastDisk`. Both use the same local Alpine 3.25.0 fixture, Moby 29.10.2, `wisp-crun`, nftables and a 2 GiB engine cgroup limit for the measured blocks. The store is on ext4. Both profiles are offline with working guest bridge networking.
- Each of six workload groups ran on four new profiles in previous, updated, updated, previous order. The first previous runs of the network and volume, Compose and restart groups preceded the build. Execution was sequential, with one active profile at a time. The [raw data](samples.csv) include 3980 timings from 24 profiles, with positive rounds used for scoring. Warmups, CLI controls, payload breakdowns and cache recovery checks are separate. The [workload summary](summary.csv) includes unscored controls.
- A monotonic Windows stopwatch covers submission through command completion in an open PowerShell session. Full runs include exit and removal. No adjustment is made for client launch time. Core and default build measurements alternate Fast and the official Docker CLI against the same engine. Four-way calls time the whole group. Build timers include preparing the archive and local export. Compose uses three services with a shared volume and DNS. Output checks, guest inspections and postcondition checks are outside the measured call.
- The median is the midpoint of the two central observations for even sample counts. The p95 is the nearest-rank 95th percentile, reported only for 20 or more observations. Median intervals use binomial order statistics under an independence assumption. Each scored measurement has 20 observations per version across two profiles. Adjacent runs share system load and caches. A few milliseconds near the target can change the count, and p95 is sensitive to individual stalls. The measurements describe this machine. The separate Rust test suites were not run.

See [the Fast guide](../../fast.md) for setup, existing profile behavior and limitations.
