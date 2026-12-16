# Wisp Fast on persistent WSL storage, 16 December 2026

[Explore 144 cases offline](index.html) · [Medians and p95](summary.csv) · [6,912 individual timings](data/samples.csv) · [Verify the measurements](harness/README.md)

**A full container session with a published TCP port took 444.5 ms, down from 722.4 ms.** An ordinary three-step directory build went from 1.70 s to 1.15 s. Both gains held in all four matched pairs. The biggest savings came from running common operations through the resident client. A simple bridge run was 12% faster and still took 346 ms.

## What improved above 100 ms

An operation qualifies here only when its previous Fast median was above 100 ms in this experiment. Each area contains a fixed [list of operations](harness/areas.py). The time saved is one minus the geometric mean of the per-operation median ratios, with equal weight per operation. The range uses the same qualifying cases in each pair. The historical target overlaps the focus areas.

| Area | Qualified | Time saved | Range by pair | Faster in all four | Slower in all four | Now under 100 ms |
| --- | ---: | ---: | --- | ---: | ---: | ---: |
| Networking | 6/12 | +29.7% | +28.5% to +31.9% | 3 | 0 | 1 |
| Complete lifecycles | 12/12 | +18.0% | +16.9% to +18.8% | 8 | 0 | 0 |
| Uncached builds | 7/7 | +22.7% | +22.3% to +24.0% | 4 | 0 | 0 |
| Historical target | 17/43 | +4.1% | +2.7% to +4.9% | 3 | 0 | 0 |

The 16.9–18.8% range across lifecycle pairs includes the complete start-to-removal paths. The two fastest network queries were already below 100 ms on previous Fast, so they contribute nothing to the 29.7% figure. Directory builds with no cache saved 14–48% at the median. Builds from prepared archives were mixed, and generating a fresh 64 MiB layer took about 6.8 seconds on either build.

### How many hit 100 ms?

The original comparison selected **43** operations whose stock Wisp medians exceeded 100 ms. These remain the only cases in the goal count. The current Fast build took **4.94% less time** by geometric mean across all 43. The 17 operations that were still over 100 ms on previous Fast saved **4.15%** overall. The new port-publishing case fell from 144 to 45 ms and remains outside the original 43.

| Original 43 | Previous Fast | Current Fast |
| --- | ---: | ---: |
| Median below 100 ms | 26 | 26 |
| p95 below 100 ms | 25 | 26 |
| All 24 measurements below 100 ms | 23 | 26 |

No original operation crossed the median threshold in either direction. Removing a bridge crossed it at p95, from 122.2 to 87.1 ms. The two cases that were at least 5% slower in every pair were already fast. Listing containers went from 1.80 to 1.97 ms and the fresh local peer echo task from 30.9 to 34.9 ms. Task cases have their own execution model and stay outside the Docker score.

## Where the savings came from

- Fast now handles more ordinary commands in the open PowerShell client, including configured runs, explicit loopback TCP ports and network inspection. Eligible quiet directory builds submit the original Dockerfile and exact inputs to integrated BuildKit. Unknown forms delegate to the bundled Docker CLI before any build submission.
- The private engine can finish an acknowledged nftables batch without waiting for the last socket close. It still waits for the kernel result. The Wisp shim also avoids redundant cleanup work for a crun container when the exact reserved group is already empty. [ADR-018](../../adr/018-fast-profile.md) describes the checks and fallback behavior.
- Both profiles use persistent storage. The new test disks ended 193 MiB larger, and the median guest peak rose about 200 MiB. Most of the memory difference appeared during the repeated 16 MiB builds, which leave images and build cache in the disposable profile. The measurement includes the guest page cache. It does not measure idle RAM or imply a fixed per-install cost.

The timing tables below use milliseconds. Positive saved percentages mean less time. The interactive report includes every control, both p95s, the reduction in each pair and all individual readings.

## Networking

| Operation | Previous median | Current median | Saved | Previous p95 | Current p95 | Four pairs |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| Create Docker bridge | 41.2 | 21.9 | +46.7% | 51.5 | 26.6 | faster |
| Remove Docker bridge | 88.6 | 62.5 | +29.5% | 122.2 | 87.1 | faster |
| Connect running container | 87.3 | 63.6 | +27.2% | 98.6 | 70.8 | faster |
| Disconnect running container | 126.9 | 122.1 | +3.8% | 165.4 | 144.3 | mixed |
| Create on named bridge | 43.3 | 46.4 | -7.2% | 51.2 | 51.3 | mixed |
| Run in existing container network | 164.3 | 150.1 | +8.6% | 179.0 | 174.5 | faster |
| Run and fetch HTTP over bridge | 387.5 | 358.6 | +7.5% | 439.2 | 377.3 | mixed |
| Four runs with HTTP | 826.0 | 746.2 | +9.7% | 909.2 | 866.1 | mixed |
| Create with a published TCP port | 144.2 | 44.8 | +69.0% | 162.9 | 55.8 | faster |
| Look up a published TCP port | 96.9 | 2.15 | +97.8% | 116.1 | 2.46 | faster |
| Inspect a network and its members | 97.0 | 2.20 | +97.7% | 105.5 | 2.45 | faster |
| Disconnect a network with --force | 205.6 | 109.0 | +47.0% | 217.5 | 124.4 | faster |

The service runs in the isolated WSL network. The HTTP runs on the default Docker bridge use the service's IP address and require the expected response from each port. The configured HTTP run in the next section also resolves the service by its alias on a user-defined network. For the published port check a second container uses host networking inside that isolated namespace to reach the address. Only the create call and the port lookup are timed individually in that exercise. Neither Windows port forwarding nor internet access is part of these numbers.

## Complete container lifecycles

| Operation | Previous median | Current median | Saved | Previous p95 | Current p95 | Four pairs |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| Run echo and remove, network off | 197.4 | 181.0 | +8.3% | 219.3 | 211.2 | faster |
| Run true and remove, network off | 206.9 | 183.7 | +11.2% | 220.9 | 207.0 | mixed |
| Run echo and remove, bridge | 394.1 | 346.4 | +12.1% | 444.3 | 412.6 | faster |
| Run true and remove, bridge | 396.5 | 359.5 | +9.3% | 434.0 | 419.3 | mixed |
| Four runs, network off | 308.2 | 314.5 | -2.1% | 376.3 | 380.5 | mixed |
| Four runs, bridge | 791.7 | 708.1 | +10.6% | 855.6 | 861.1 | faster |
| Container session, network off | 274.9 | 259.8 | +5.5% | 302.8 | 286.6 | mixed |
| Container session, default bridge | 468.1 | 427.2 | +8.7% | 564.3 | 461.3 | faster |
| Configured run and remove, network off | 292.8 | 181.7 | +37.9% | 327.9 | 203.2 | faster |
| Configured run, DNS, HTTP and remove | 528.9 | 389.5 | +26.4% | 575.7 | 443.1 | faster |
| Create, start, exec, stop and remove, network off | 333.8 | 215.3 | +35.5% | 392.3 | 230.5 | faster |
| Create, start, exec, port, stop and remove | 722.4 | 444.5 | +38.5% | 768.9 | 557.2 | faster |

A one-shot run includes creation, start, execution, exit and removal. The two configured runs also check the injected environment variable, working directory and hostname. The published session creates a container with an init process, memory limit and TCP binding, starts it, checks the environment and memory limit via exec, looks up the port, stops the service and removes the container. Its network-off counterpart omits the port. The older bridge and network-off sessions retain the [original nine operations](../2026-12-15-three-way/harness/workflow.ps1).

## Uncached builds

| Operation | Previous median | Current median | Saved | Previous p95 | Current p95 | Four pairs |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| Uncached build, three RUN steps | 1,167.7 | 1,150.9 | +1.4% | 1,232.5 | 1,263.0 | mixed |
| Same build, network off | 541.3 | 544.7 | -0.6% | 597.5 | 572.4 | mixed |
| Directory build, three RUN steps | 1,698.5 | 1,146.9 | +32.5% | 1,815.1 | 1,232.3 | faster |
| Directory build, three RUN steps, network off | 1,077.6 | 559.8 | +48.1% | 1,152.1 | 590.0 | faster |
| Directory build with a 32 KiB COPY | 950.6 | 494.3 | +48.0% | 1,187.8 | 526.6 | faster |
| Uncached directory with 16 MiB COPY and SHA-256 | 1,414.9 | 1,215.5 | +14.1% | 1,468.9 | 1,513.0 | faster |
| Uncached archive with 16 MiB COPY and SHA-256 | 1,148.5 | 1,220.1 | -6.2% | 1,338.5 | 1,427.7 | mixed |

Every case above passes `--no-cache` to the same integrated BuildKit solver, retains all Dockerfile instructions and waits for a tagged image. The test then inspects that image and runs it to check the output. The three-step Dockerfile writes three files in three separate `RUN` instructions. Directory times include walking the context and sending it. The two three-step archive times include creating the tar. The 16 MiB upload starts from a prepared tar. Its timing includes the entire build through image export. The directory variant follows it each round with the same payload. Compare each variant across builds, since the second run can benefit from warm file and content caches. Per-round source data changes, and SHA-256 checks run on the host and in the built image. The 32 KiB case alternates normal and read-only files, including fractional timestamps. [COPY verification data](data/copy.csv) records the metadata both during and after the build.

### Why the prepared archive needs a separate check

The full suite measured the prepared 16 MiB archive at **1,148.5 ms before and 1,220.1 ms after**. That is a 6.2% slowdown including COPY, a SHA-256 step and export. The direction varied across pairs. The 16 MiB directory case had a faster median but also a higher p95.

In a separate follow-up, two resident clients alternated on each of four live engines. Each client built 12 distinct 16 MiB payloads per profile. Client order reversed every round. The second profile for each engine reversed which payloads each client received. Each result had to match its exported image ID and pass the in-image SHA-256 check. These [96 additional builds](data/archive-clients.csv) are outside the main result.

| Engine | Trials per client | Previous client | Current client | Saved |
| --- | ---: | ---: | ---: | ---: |
| Previous, profile 1 | 12 | 1,225.4 | 1,145.2 | +6.5% |
| Current, profile 2 | 12 | 1,263.9 | 1,176.7 | +6.9% |
| Current, profile 3 | 12 | 1,218.8 | 1,198.7 | +1.7% |
| Previous, profile 4 | 12 | 1,175.7 | 1,176.9 | -0.1% |
| All | 48 | 1,218.8 | 1,183.8 | +2.9% |

A [Windows transfer control](data/windows-pipe.csv) sent the same 16 MiB tar payload 24 times per client to a local test receiver. The median time to drain it fell from 19.69 to 14.96 ms. That control excludes the engine, file extraction, execution and export. The two follow-ups give no consistent evidence that the sender caused the slower end-to-end result. They leave the source of the difference unresolved.

## Controls

| Operation | Previous median | Current median | Saved | Previous p95 | Current p95 | Four pairs |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| Bundled Docker control with the same COPY | 970.9 | 960.0 | +1.1% | 1,039.2 | 1,032.2 | mixed |
| Fresh 64 MiB image layer | 6,666.5 | 6,787.2 | -1.8% | 6,921.6 | 6,926.9 | mixed |
| Rebuild unchanged image | 156.0 | 159.5 | -2.3% | 199.6 | 199.9 | mixed |
| Rebuild after editing final input | 510.7 | 502.5 | +1.6% | 567.2 | 610.2 | mixed |
| One-shot true, network off | 201.6 | 187.9 | +6.8% | 264.8 | 204.2 | mixed |
| One-shot true, bridge | 378.3 | 350.7 | +7.3% | 416.4 | 388.8 | mixed |

The forwarded COPY invokes the bundled Docker CLI on both builds with the same context. The 64 MiB layer miss generates fresh random data, hashes and compresses it. A changed instruction forces a miss. The following two cases reuse the expensive layer, first unchanged and then after a payload edit. Each build verifies the blob and payload hashes. A new random layer must change the blob hash and both reuse cases must preserve it. The API controls call the engine directly, bypassing the resident shell. Prepared tasks, direct API controls and tar creation alone contribute nothing to the 100 ms goal.

## Startup and resource use

| Resource or phase | Previous | Current |
| --- | ---: | ---: |
| New profile through first list, ms | 5,731.01 | 5,864.87 |
| First restart through list, ms | 1,232.07 | 1,212.43 |
| Second restart through list, ms | 1,356.84 | 1,217.86 |
| Restart with saved data through list, ms | 3,218.08 | 3,283.83 |
| Stop through guest unload, ms | 398.87 | 392.55 |
| Final VHDX file, MiB | 1,677.00 | 1,870.00 |
| Image import with a fresh Docker CLI, ms | 623.75 | 638.73 |
| First run with a fresh Docker CLI, ms | 446.57 | 469.29 |
| Guest cgroup CPU, s | 293.21 | 294.37 |
| Windows daemon CPU, s | 14.05 | 12.84 |
| Resident client CPU, s | 5.13 | 5.23 |
| Guest cgroup peak, MiB | 1,182.98 | 1,382.88 |
| Windows daemon peak working set, MiB | 26.14 | 26.04 |
| Resident client peak working set, MiB | 19.69 | 28.01 |
| Machine CPU busy, % | 22.28 | 23.54 |
| Machine CPU across all processes, s | 1,440.27 | 1,443.91 |

Values are medians across the four profiles per build. Startup includes the first successful container list. The machine already had the WSL VM running. Both builds use a fresh bundled Docker client for image import and the first network-off run. Each profile was stopped and reopened repeatedly. Stop time uses the median of those stops per profile. VHDX size is the final file length. It can include freed blocks.

Guest and daemon CPU counters cover the Docker workload from the start of `core` to the end of `ioarchive`, including setup, warm-up, validation and cleanup within those blocks. Peak memory uses the reported high-water marks at the end of that interval. Guest readings are for Wisp's cgroup, including file cache. The resident client figures exclude separately launched Docker and plugin processes. Machine-wide CPU includes other Windows activity and covers the whole profile run. It cannot be attributed solely to Wisp.

## Transfer rates

| Transfer | Unit | Previous median | Current median |
| --- | --- | ---: | ---: |
| Read 16 MiB from stdout | MiB/s | 26.39 | 27.06 |
| Send 16 MiB to stdin | MiB/s | 30.51 | 32.20 |
| Read 200 MB from stdout | MB/s | 71.83 | 73.06 |
| Write 32 MiB to volume and sync | MiB/s | 74.21 | 81.40 |
| Read 32 MiB from volume | MiB/s | 81.53 | 91.29 |
| Write 32 MiB to Windows bind and sync | MiB/s | 43.30 | 45.74 |
| Read 32 MiB from Windows bind | MiB/s | 50.90 | 53.39 |

Higher rates mean more data per second. These are medians of the 24 individual rates, including container creation and removal. MB uses decimal units and MiB uses binary units. Volume and bind writes include a file sync. The interactive report also shows each transfer's elapsed time in milliseconds.

## Conditions and integrity

- The two local development snapshots used different uncommitted changes at the same base commit. [SHA-256 identities](data/artifacts.json) distinguish the Windows clients, agent, shim and prepared disks. The earlier snapshot matches the previous three-version comparison. Moby 29.10.2, crun, the official client and the Buildx and Compose plugins match across both versions.
- The [test PC](data/platform.json) ran Windows 11 Pro, PowerShell 7.6 and WSL 2. Each temporary home lived on the C drive's NVMe SSD. The worktrees and frozen bundles were on G. After the initial profile installation, each run set the same 2 GiB Wisp cgroup cap. Both setups used overlay2, nftables, a persistent ext4 disk in ordered mode with write barriers and the same local Alpine 3.25.0 image. No RAM-backed engine or global WSL changes were used.
- All eight runs started from a fresh private engine and disk. Previous Fast ran first in pairs 1 and 4. Current Fast ran first in pairs 2 and 3. Each pair used the same seed and workload order. Only rounds 1 through 6 count. Every operation therefore has 24 timings for each build. The suite includes all 130 cases with resident results in the earlier study, plus 14 focused operations. This is a new Fast-to-Fast comparison. See the [earlier study](../2026-12-15-three-way/README.md) for stock Wisp and the older Wisp shim.
- Medians average the two middle readings. Nearest-rank p95 is the second slowest of 24. A positive reduction means less elapsed time. The columns headed “Four pairs” require at least 5% faster or slower in every pair's six-round medians. “Mixed” includes small changes, different directions and gains that missed that threshold in at least one pair. This measures practical repeatability on one computer. Four pairs cannot establish precise tail behavior or broad statistical significance.
- The main suite verified 6,912 timed calls without a failed sample, an out-of-memory event or a compiler observed in the host snapshots. The runner also checked 1,400 shell replies, including warm-ups. Available physical memory stayed above 14 GiB. The [profiles](data/profiles.csv), [starts](data/startup.csv), [stops](data/shutdown.csv), [resource data](data/resources.csv) and [persistence checks](data/persistence.csv) accompany the timings. Each engine restart check verified the saved image, network, container, read-only settings, volume behavior, DNS alias and flushed contents. The runner verified cleanup of each test distro and its temporary home.

See the [verification and live replay instructions](harness/README.md) and [the implementation boundaries](../../fast.md).
