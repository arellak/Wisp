# Three versions of Wisp on the same Windows PC

[Interactive comparison](index.html) · [All operations](operations.md) · [Measurement notes](method.md) · [Raw timings](data/samples.csv) · [How to verify](harness/README.md)

**Fast helps even if you keep your Docker commands. Keeping the client open is what gets most of the target operations under 100 ms.** Across 43 cases with an original and rerun stock median above 100 ms, Fast with the ordinary CLI took **18.3% less time than stock and 21.2% less than Custom** by geometric mean. The resident path took **84.4% less than stock and 85.0% less than Custom**. It passed the deadline on **26 medians and 24 p95s**. Each of the three fresh-CLI paths passed zero.

The distinction matters in practice. A container start fell from 346 ms on stock to 203 ms with Fast CLI and 86 ms with Fast resident. A full bridge run still took 409 ms with Fast resident. Running a command inside an already running container took 19 ms.

Stock is the original runc build. Custom is the older Wisp shim with runc. Fast is the current local build with the Wisp shim, crun and a persistent Fast disk. All three still use Moby 29.10.2. **Fast CLI** launches the same `docker.exe` as the older editions. **Fast resident** uses the same Fast engine through the already open PowerShell client.

To get the resident timings, start the persistent profile with `Start-WispFast -FastDisk` and use `Invoke-WispFast` in that same PowerShell session. Running `docker.exe` on the Fast engine gives the Fast CLI column. All timings below use disk storage.

## Did it beat 100 ms?

The first 15 operations are included in the original 34. Nine shared network and volume cases bring the historical list to 43. **43** also exceeded 100 ms at the rerun stock median. Only those cases count in the last three columns.

| Path | Primary 15 | Original 34 | Median <100 ms | p95 <100 ms | All 24 calls <100 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Stock | 0/15 | 0/34 | 0/43 | 0/43 | 0/43 |
| Custom | 0/15 | 0/34 | 0/43 | 0/43 | 0/43 |
| Fast CLI | 0/15 | 0/34 | 0/43 | 0/43 | 0/43 |
| Fast resident | 12/15 | 19/34 | 26/43 | 24/43 | 20/43 |

The first two columns count medians. All thresholds use unrounded times. There were four new profiles per path with six measured calls per case in each. For p95 we take the second slowest of the 24. A case can pass p95 with one call over budget.

## How much changes?

Positive percentages below mean less time. The aggregate gives equal weight to each case using the geometric mean of elapsed-time ratios. The typical case is the median change across operations. Faster and slower require a change greater than 5%. The final column shows the range of aggregate changes across the four waves.

| New path vs reference | Aggregate saved | Typical saved | Faster | Within 5% | Slower | Wave range |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Custom vs Stock | -3.7% | -0.8% | 3 | 27 | 13 | -7.0% to -1.2% |
| Fast CLI vs Stock | +18.3% | +13.0% | 31 | 12 | 0 | +11.5% to +20.7% |
| Fast CLI vs Custom | +21.2% | +13.8% | 27 | 16 | 0 | +17.3% to +23.7% |
| Fast resident vs Stock | +84.4% | +75.8% | 43 | 0 | 0 | +84.1% to +84.8% |
| Fast resident vs Custom | +85.0% | +76.2% | 43 | 0 | 0 | +84.3% to +85.3% |
| Fast resident vs Fast CLI | +80.9% | +72.7% | 42 | 1 | 0 | +80.4% to +82.2% |

The resident client takes a single memory snapshot and uses a different, fully timed build path. Excluding that snapshot and the four builds leaves 38 cases. **Fast resident still finished under 100 ms on 25/38 medians and 23/38 p95s.** Against stock, Fast CLI saved 19.4% on that set. Fast resident saved 84.9%. The headline comparison uses every qualifying case, including regressions.

The median of the individual percentage reductions on the resident path was 75.8% against stock. If you did each of the 43 things once at its median, the sum would fall from 29.0 s on stock to 24.8 s with Fast CLI or 16.1 s with Fast resident. That last change is **44.5% less total time**. Slow builds and computation dominate the sum. This is a hypothetical mix. The next table measures complete sequences directly.

Fast CLI was over 5% faster than stock on 31 of 43 medians and within 5% on the other 12. It beat stock by more than 5% in every wave on 22 cases. The resident path cleared that margin in every wave on all 43. The earlier custom runtime was close to stock on many calls, but four execs into a single container took 480 ms instead of 293 ms.

## Two everyday workflows

These are wall-clock times for complete scripts on a ready engine. Each cell gives median / p95 in milliseconds from 20 runs. The inventory performs five queries. Each container session runs nine commands including three execs that write, read and remove a unique value.

| Time in ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| Inventory, five sequential Docker commands | 599.6 / 645.3 | 597.0 / 662.4 | 614.1 / 654.6 | 8.73 / 9.98 |
| Container session, network off | 1,859.5 / 1,923.4 | 1,885.3 / 1,996.9 | 1,397.9 / 1,465.4 | 298.0 / 330.4 |
| Container session, default bridge | 2,055.5 / 2,203.0 | 2,091.7 / 2,241.5 | 1,617.1 / 1,733.7 | 484.0 / 518.3 |

The bridge session fell from 2.06 s on stock and 2.09 s on Custom to 1.62 s with Fast CLI. Keeping the Fast client open brought it to **484 ms**, saving about 1.57 s per session against stock. Even with networking disabled, this nine-command session still took 298 ms on Fast resident.

The inventory shows where the choice of client matters most. Five consecutive queries took about 600 ms on stock, 597 ms on Custom and 614 ms with Fast CLI. Fast resident completed the whole sequence in **8.73 ms** at the median. All 20 resident trials finished under 100 ms.

## What you would notice

Times below are medians in milliseconds. One-shot commands include creating, starting, waiting for and removing the container. Group times run through the last job.

| Time in ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| Start docker --version | 117.0 | 114.0 | 118.0 | — |
| List containers | 122.6 | 123.0 | 120.8 | 2.01 |
| Inspect Alpine image | 125.6 | 124.3 | 123.9 | 2.89 |
| Create, network off | 206.2 | 197.1 | 165.3 | 51.1 |
| Start, network off | 346.3 | 325.8 | 203.4 | 86.4 |
| Exec echo | 232.6 | 225.4 | 148.2 | 19.1 |
| Four execs into one container | 292.7 | 480.3 | 192.1 | 27.0 |
| Stop, network off | 237.3 | 319.4 | 199.5 | 77.6 |
| Remove stopped container | 137.4 | 138.7 | 134.0 | 13.6 |
| Run echo and remove, network off | 511.5 | 589.6 | 324.2 | 208.6 |
| Run echo and remove, bridge | 738.2 | 807.6 | 518.0 | 409.0 |
| Four runs, bridge | 1,163.9 | 1,176.7 | 953.8 | 822.4 |
| Run and fetch HTTP over bridge | 734.1 | 801.4 | 525.7 | 412.8 |
| Connect running container | 231.2 | 239.7 | 216.3 | 83.9 |
| Disconnect running container | 253.2 | 268.3 | 231.7 | 125.2 |
| Restart | 456.2 | 504.1 | 273.4 | 149.5 |
| Hash 192 MiB and write 1,024 files | 2,364.1 | 2,383.1 | 2,290.1 | 2,125.8 |
| Compose up, wait for three services | 2,013.6 | 1,962.1 | 1,475.5 | 1,302.4 |
| Compose down with volumes | 963.9 | 1,036.0 | 893.4 | 717.5 |
| Uncached build, three RUN steps | 2,064.8 | 2,042.5 | 1,673.6 | 1,251.9 |
| Fresh 64 MiB image layer | 7,644.5 | 7,667.1 | 7,197.8 | 6,926.4 |
| Rebuild unchanged image | 713.0 | 691.5 | 669.6 | 164.9 |
| Rebuild after editing final input | 1,110.6 | 1,082.7 | 966.1 | 523.5 |

The standalone `docker --version` control took 114–118 ms at the median across all three engines. Even this local command crossed the target before asking the daemon to do any container work. With a resident client, `ps` took 2.01 ms. With a fresh CLI, the same Fast engine took 120.8 ms.

Only two resident cases passed the median deadline while missing p95. Starting a network-disabled container took 86.4 ms at the median and 104.1 ms at p95, with 20 of 24 calls below 100 ms. Removing a bridge took 75.6 and 108.3 ms, with 19 of 24 below 100 ms. Disconnecting from a bridge was still over budget at the median at 125.2 ms.

**Cache hits changed more than fresh builds.** An unchanged image took 713 ms on stock, 670 ms with Fast CLI and 165 ms with Fast resident. Generating a fresh random 64 MiB image layer took 7.64 s, 7.20 s and 6.93 s respectively. The CPU and small-file job still took 2.13 s on the resident path.

## Did the slower CLI responses repeat?

Nine Fast CLI p95s were more than 5% higher than stock in the main comparison. Several slow queries clustered in the third Fast CLI wave. Windows averaged 50% CPU use across that core block, compared with 24–28% in the other three Fast CLI waves. These readings include the benchmark itself and do not establish the cause.

We repeated those nine cases on one fresh profile per path with 100 measured trials per case. Each column gives p95 in milliseconds. In the last column a positive number means Fast took **longer** than stock. These separate trials leave the main comparison unchanged.

| Operation | Stock, 24 | Fast CLI, 24 | Stock, 100 | Fast CLI, 100 | Repeat time change |
| --- | ---: | ---: | ---: | ---: | ---: |
| List containers | 141.8 | 178.4 | 144.4 | 134.7 | -6.7% |
| List images | 142.0 | 178.0 | 146.8 | 141.8 | -3.4% |
| List volumes | 139.8 | 168.9 | 147.2 | 133.0 | -9.7% |
| Inspect Alpine image | 148.4 | 175.6 | 152.8 | 152.1 | -0.5% |
| Remove stopped container | 153.4 | 191.5 | 149.9 | 145.0 | -3.2% |
| List five services | 147.0 | 156.7 | 135.1 | 128.5 | -4.9% |
| Unpause | 179.0 | 191.0 | 154.6 | 148.1 | -4.2% |
| Create Docker bridge | 183.1 | 204.2 | 193.2 | 192.8 | -0.2% |
| Create unnamed volume | 151.6 | 183.2 | 146.4 | 141.8 | -3.2% |

Fast CLI remained more than 5% slower at p95 on **0 of 9** repeated cases. The new p95 is the 95th sorted call. A single additional profile for each path gives a better view of individual slow calls but cannot isolate machine load from engine behavior.

## The engine without CLI startup

Each cell shows median / p95 in milliseconds. A single driver makes the same requests on fresh named pipes. Exec includes reading the response and confirming the final exit code. The one-shot controls use explicit create, start, wait and removal with an init process.

| Time in ms | Stock | Custom | Fast |
| --- | ---: | ---: | ---: |
| List containers via API | 2.78 / 3.47 | 2.68 / 3.57 | 2.12 / 2.72 |
| Create via API | 70.3 / 78.4 | 73.1 / 84.3 | 46.9 / 49.8 |
| Start via API | 217.5 / 242.4 | 203.2 / 217.7 | 85.1 / 93.5 |
| Exec echo with exit check | 101.0 / 109.6 | 96.8 / 104.4 | 22.3 / 26.0 |
| 4× exec, same container | 122.6 / 142.2 | 330.9 / 362.7 | 30.8 / 39.1 |
| 4× exec, separate containers | 119.1 / 132.3 | 126.6 / 143.3 | 30.7 / 37.6 |
| 8× exec, same container | 158.4 / 182.0 | 655.4 / 690.6 | 47.8 / 75.6 |
| 8× exec, separate containers | 155.4 / 192.4 | 170.9 / 215.3 | 47.9 / 59.4 |
| Stop via API | 112.2 / 132.9 | 192.5 / 203.8 | 74.8 / 83.5 |
| Remove via API | 14.9 / 16.9 | 15.9 / 18.3 | 13.2 / 16.1 |
| One-shot true, network off | 382.5 / 409.4 | 467.8 / 481.9 | 204.9 / 217.8 |
| One-shot true, bridge | 616.0 / 636.2 | 688.3 / 779.1 | 402.1 / 435.9 |

**The engine itself got faster.** With the same direct API driver, an exec fell from 101 ms on stock and 97 ms on Custom to 22 ms on Fast. Eight simultaneous execs into one container took 158 ms, 655 ms and 48 ms respectively. The earlier custom runtime was much quicker with eight separate containers at 171 ms. Fast stayed near 48 ms in both arrangements.

The direct API also shows what the resident client cannot remove. The complete one-shot job on Fast took 205 ms with networking off and 402 ms on a bridge. A process that can stay alive between commands avoids paying that full lifecycle cost each time.

## Persistent I/O and transfers

Throughput includes full container startup and removal. Higher is better. The 200 MB transfer uses decimal megabytes. Other transfers use MiB.

| Operation | Unit | Stock | Custom | Fast CLI | Fast resident |
| --- | --- | ---: | ---: | ---: | ---: |
| Read 16 MiB from stdout | MiB/s | 16.0 | 14.7 | 21.2 | 25.1 |
| Send 16 MiB to stdin | MiB/s | 17.9 | 17.1 | 24.1 | 29.6 |
| Read 200 MB from stdout | MB/s | 61.0 | 61.1 | 67.4 | 70.5 |
| Write 32 MiB to volume and sync | MiB/s | 40.7 | 38.0 | 57.3 | 74.2 |
| Read 32 MiB from volume | MiB/s | 43.2 | 40.4 | 60.6 | 77.3 |
| Write 32 MiB to Windows bind and sync | MiB/s | 28.1 | 26.9 | 35.1 | 41.3 |
| Read 32 MiB from Windows bind | MiB/s | 30.7 | 29.8 | 38.4 | 47.1 |

| Median / p95 in ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| Exec, 4 MiB pipe round trip | 235.6 / 273.6 | 233.8 / 249.0 | 155.4 / 166.6 | 40.9 / 69.2 |
| Run, 4 MiB pipe round trip | 556.2 / 604.2 | 650.0 / 708.5 | 376.6 / 397.8 | 268.0 / 341.7 |
| Exec 24 separate fsync writes | 355.4 / 374.6 | 352.9 / 383.7 | 261.4 / 276.6 | 134.5 / 158.7 |

The 32 MiB synchronized volume write took 787 ms on stock, 843 ms on Custom, 559 ms on Fast CLI and 431 ms on Fast resident. Writing the same payload through a Windows bind still took 774 ms with Fast resident. For data that can live inside WSL, the named volume was the quicker option here.

Inside an existing container, 24 separately synchronized writes fell from 355 ms on stock to 261 ms on Fast CLI and 135 ms on Fast resident. This includes launching the command and waiting for it to finish. The figures measure the whole operation and cannot isolate a particular filesystem change. Large transfers saw smaller gains. Sending 200 MB to stdout took 3.28 s on stock and 2.84 s on Fast resident.

## Startup and resources

The table gives medians. The WSL VM was running and the test guest was stopped before each warm reopen. Timing starts at daemon launch or entry to the already loaded Fast PowerShell module and ends after the first successful container list. All paths use the Docker CLI for local image import and the first echo.

| Elapsed ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| Reopen to first list | 2,045.8 | 1,975.3 | 1,379.2 | 1,328.3 |
| Engine only | 1,867.0 | 1,816.0 | 1,216.0 | 1,231.5 |
| Through guest launch | 1,005.0 | 1,000.0 | 528.5 | 526.5 |
| containerd stage | 186.5 | 183.5 | 186.5 | 178.5 |
| Docker stage | 452.0 | 471.0 | 436.5 | 468.0 |
| Stop through guest unload | 457.6 | 445.5 | 525.7 | 460.4 |
| Import local Alpine | 691.3 | 708.2 | 617.6 | 651.2 |
| First Docker echo | 587.7 | 657.6 | 464.2 | 472.9 |

Each path had one dedicated resource profile. After a 10-second settling period, six 10-second windows sampled memory once a second. The Linux totals include file cache and the supervisor pages represented in proportional set size (PSS). CPU rates are percentages of one logical core. Treat these short windows as snapshots.

| Counter | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| Idle Linux total, MiB | 213.1 | 212.1 | 212.8 | 213.1 |
| Idle anonymous, MiB | 37.9 | 35.7 | 34.0 | 34.1 |
| Windows daemon private, MiB | 6.62 | 6.62 | 6.63 | 6.57 |
| Resident client private, MiB | — | — | — | 1.21 |
| Idle Linux CPU, % | 0.16 | 0.20 | 0.23 | 0.21 |
| Five sleepers, MiB | 244.5 | 226.7 | 224.6 | 224.8 |
| 20 sleepers, MiB | 327.7 | 258.0 | 253.1 | 253.3 |
| Growth over idle, MiB | 114.5 | 45.9 | 40.3 | 40.2 |
| 20 supervisors PSS, MiB | 77.81 | 10.58 | 4.88 | 4.87 |
| Supervisor threads | 204 | 20 | 20 | 20 |
| 20 sleepers Linux CPU, % | 0.46 | 0.45 | 0.63 | 0.60 |
| Half-core workload, % | 50.00 | 50.00 | 50.00 | 50.00 |
| Main suite guest peak, MiB | 680.2 | 681.9 | 670.3 | 670.4 |
| Main suite guest CPU, s | 418.1 | 368.4 | 258.2 | 255.5 |
| Main suite VHDX growth, MiB | 928.0 | 896.0 | 640.0 | 640.0 |

An empty engine used about 213 MiB of Linux memory on every path. With 20 sleeping containers, stock rose by **114.5 MiB**, Custom by **45.9 MiB** and Fast by **40.3 MiB** with the CLI or **40.2 MiB** with the resident client. Most of the savings over stock were already present in Custom. The supervisors alone accounted for 77.8 MiB of proportional memory on stock, 10.6 MiB on Custom and 4.9 MiB on Fast. These figures overlap the Linux totals.

The Windows resident client added about 1.2 MiB of private working set in the open PowerShell session. That excludes PowerShell itself. With 20 sleepers, Fast used about 0.6% of one Linux CPU versus 0.46% for stock. One 10-second window per state is too short to establish a long-term CPU difference.

Warm reopening through the first list took 2.05 s on stock, 1.98 s on Custom, 1.38 s on Fast CLI and 1.33 s on Fast resident. The VM was already loaded. A cold VM start can take longer.

Across the main workload blocks, the Fast CLI guest used 258 CPU seconds versus 418 on stock and 368 on Custom. These counters include setup and verification inside each block. Fresh Windows CLI processes and plugins are outside the guest counters. Guest peak memory changed little, from about 680 MiB on stock to 670 MiB on Fast. The VHDX growth figures describe file length, which can differ from physical disk allocation.

Each resource profile also went through one [clean restart and readback](data/persisted.csv). The checks cover saved image and container identities, a flushed volume, a read-only subpath, the bridge and DNS aliases. A clean restart does not establish recovery after abrupt power loss.

## Short tasks on Fast

Fast tasks run isolated commands without a Docker container identity. The warm cases start with a prepared local image. Saved-image verification after a clean restart begins once the engine is ready. Each case has 24 measured trials across two fresh profiles and stays outside the Docker score.

| Fast resident | Median ms | p95 ms | Under 100 ms |
| --- | ---: | ---: | ---: |
| Cold import and run | 564.0 | 642.5 | 0/24 |
| Prepare after pruning | 537.0 | 598.8 | 0/24 |
| Prepared echo | 33.2 | 37.9 | 24/24 |
| Echo by tag | 32.5 | 41.0 | 24/24 |
| Four prepared echo jobs | 46.2 | 62.4 | 24/24 |
| Four jobs, private local peer each | 51.0 | 75.8 | 24/24 |
| Docker control, HTTP | 411.2 | 451.5 | 0/24 |
| Private peer, HTTP | 37.6 | 48.2 | 24/24 |
| Private bridge, HTTP | 89.9 | 115.1 | 19/24 |
| Verify saved Alpine and prepare | 85.6 | 95.0 | 24/24 |
| First prepared job after restart | 51.5 | 73.8 | 24/24 |

For short jobs that can use the task interface, a prepared echo took **33.2 ms** at the median. Importing the image and running the first job took 564 ms. After a clean restart, verifying and preparing a saved image took 85.6 ms once the engine was ready. The first job then took 51.5 ms at the median, including checks that files from earlier runs were absent. The two steps are timed separately.

The network choice matters even for a tiny HTTP request. With a private local peer, all 24 jobs finished under 100 ms. Even four such jobs together finished under 100 ms in all 24 trials. With a bridge, a single job met that target in 19 of 24 trials and reached 115 ms at p95. The Docker control took 411 ms at the median and includes the full container lifecycle. Use the Docker results when the job needs Docker identity and lifecycle management.

## Checks and boundaries

From 2026-12-15 18:55 through 2026-12-15 21:45 UTC, 32 verified disposable profiles produced **11,888 measured timing rows** and 2,092 unscored warmups or setup rows. These include nested timings. The main comparison accounts for 9,216 measured rows. The host monitor saw 0 of 8,898 samples with compiler processes. The minimum reported free physical memory was 15.3 GiB. No measured profile reported an out-of-memory kill.

These measurements describe this Windows 11 PC and its WSL 2 configuration. Every path used a dedicated test guest, persistent disk storage and a private network with nftables. The earlier releases needed an isolation wrapper inside their temporary guests. The shared Docker client and plugins were on a USB volume. The custom host executables were on the internal SSD, while the stock and Fast executables were on the USB volume. This can affect process launch and startup times.

The benchmark covers local workloads. It does not measure internet pulls, GUI performance or an installation from scratch. Fast combines runtime, storage, agent and client changes, so the results cannot assign a precise share of the improvement to each change. The two older versions share an application version number. The [artifact hashes](harness/versions.json) distinguish them and identify the local Fast build.

The [attempt log](attempts.md) lists excluded pilots and incomplete attempts. The [full scorecard](operations.md), [per-wave measurements](waves.csv), [relative changes](differences.csv), [aggregate effects](effects.csv), [previous Fast measurements](repeatability.csv) and [checksums](SHA256SUMS) are included for independent review.
