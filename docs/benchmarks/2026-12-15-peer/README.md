# Wisp Fast single-peer tasks on persistent WSL storage

15 December 2026 · [Explore the measurements](index.html) · [Run the example](#try-it-locally) · [Task timings](samples.csv) · [Original workloads](score.csv)

This report covers three builds through the x64 allocator change. “Current” refers to the third build in these tables. See the [final results](../2026-12-15-recheck/README.md) for the later build with read-ahead. The interactive chart includes all four builds.

Use `task run --peer` for short, unprivileged work that needs a single service in the same Fast profile. On the third x64 build one prepared HTTP job took **38.60 ms** at the median and **46.45 ms** at p95. **60 of 60** completed in less than 100 ms. Four such jobs together took **49.17 ms** at the median, counting the time to finish all four. The caller waits for verified cleanup.

For a real Docker container the resident client's `run --rm` with the HTTP request took **408.94 ms** at the median. It created a visible container on the Docker bridge and waited for removal. A Fast task has a fresh isolated workspace and no Docker identity. It can reach one explicitly selected private port. No task result replaces a Docker benchmark result.

## Which previously slow operations finished under 100 ms?

**4 of 5 eligible task cases** crossed below 100 ms at the median. Including three full Docker controls, **4 of 8** eligible operations crossed the threshold and **1 of 8** reached it at p95. This score uses the matched original peer build below as its baseline. Jobs that were already below 100 ms remain visible as checks. The original Docker workload selection is [scored separately](#original-docker-workload-check).

The three guest builds used the same Windows client, the same offline persistent disk format and the same commands. In the [artifact list](artifacts.csv) use the `release` entries for the Windows executables and module across all three. Only the guest archive and disk change. The list also records the older Windows executables saved with their bundles.

- **Original** used the first implementation of the private peer feature. Network removal waited for crun and workspace cleanup. This is the baseline for the table below.
- **Overlap** could remove the private bridge once task exit and an empty cgroup were confirmed, while crun completed its own teardown. Reuse of the task's network is always forbidden.
- **Current** also changed the x64 Fast linker to curb memory retention. The allocator comparison uses uninstrumented builds. The `previous` archive was used for upgrade testing only.

The three build columns show medians in milliseconds. The last two columns describe the current build. Bold rows had original medians strictly above 100 ms. `On demand` bypasses the unused network reserve and `by tag` repeats the image lookup. Networked tasks without either qualifier use the prepared image ID and can take one previously unused network.

| Operation | Original | Overlap | Current | Current p95 | Below 100 ms |
|---|---:|---:|---:|---:|---:|
| HTTP, single peer | 37.75 | 38.41 | 38.60 | 46.45 | 60/60 |
| **HTTP, private bridge** | 101.59 | 85.03 | 84.05 | 116.66 | 44/60 |
| HTTP, single peer on demand | 39.42 | 38.29 | 39.60 | 45.59 | 60/60 |
| **HTTP, bridge on demand** | 107.88 | 88.16 | 84.66 | 111.67 | 47/60 |
| HTTP, single peer by tag | 40.49 | 39.63 | 41.01 | 47.41 | 60/60 |
| **HTTP, bridge by tag** | 104.08 | 91.80 | 89.56 | 112.88 | 43/60 |
| Four HTTP jobs, single peer each | 50.99 | 49.18 | 49.17 | 69.54 | 60/60 |
| **Four HTTP jobs, bridge each** | 156.05 | 148.43 | 143.84 | 177.97 | 0/60 |
| Echo, offline | 32.09 | 31.73 | 33.95 | 40.17 | 60/60 |
| Echo, single peer | 34.30 | 34.07 | 32.74 | 38.57 | 60/60 |
| Echo, single peer on demand | 34.10 | 34.18 | 33.88 | 39.61 | 60/60 |
| Echo, private bridge | 90.57 | 76.20 | 77.41 | 98.84 | 57/60 |
| **Echo, bridge on demand** | 100.23 | 77.97 | 78.08 | 98.77 | 58/60 |
| True, offline | 31.83 | 33.58 | 31.32 | 38.44 | 60/60 |
| True, single peer | 32.56 | 33.47 | 33.81 | 39.65 | 60/60 |
| True, private bridge | 97.29 | 75.87 | 77.62 | 107.08 | 51/60 |
| **Docker run and remove, echo** | 403.78 | 406.06 | 406.18 | 461.49 | 0/60 |
| **Docker run and remove, true** | 410.43 | 406.97 | 411.23 | 451.40 | 0/60 |
| **Docker run and remove, HTTP** | 408.09 | 415.93 | 408.94 | 489.78 | 0/60 |

The default peer saved a median of **50.68 ms** relative to the private bridge within the same rounds. The bridge's median was 84.05 ms and p95 was 116.66 ms. Four separate bridges took 143.84 ms at the median. Four default peers completed **60/60** groups under 100 ms. Time per group includes all four jobs. There were no failed measurements in the comparison.

All four cases that crossed the threshold ran one job on a private bridge. Their original median intervals all included 100 ms. Their current upper bounds range from 84.44 to 96.36 ms. The exact count is sensitive to baseline variation. For prepared HTTP the median improved in both orders, from 100.68 to 81.55 ms and from 104.43 to 88.09 ms. The first bridge request in each new profile still took 117.17 and 107.27 ms respectively. See [the intervals](summary.csv) and [all calls](samples.csv).

## What the agent waits for

The [agent traces](phases.csv) were recorded separately from the table. Each build ran 20 additional measured rounds with the same order. We collected the trace file before the parallel block, so it contains only serial tasks. Each CSV row is a request and offsets use the Linux runner's monotonic clock. A protected file in `/run` enables timing. The agent logs numbers only. Negative values mean an event did not apply or was unavailable in that version. A trace ends before the result travels back through the Windows client. The end-to-end tables use PowerShell's full elapsed time. The table below shows median offsets in milliseconds.

| Prepared HTTP task | Acquired | First output | crun exit | Teardown complete | Refilled | Total inside runner |
|---|---:|---:|---:|---:|---:|---:|
| Original, single peer | 0.63 | 17.27 | 35.95 | 37.10 | 5.22 | 37.10 |
| Original, private bridge | 0.62 | 23.45 | 39.83 | 96.82 | 14.48 | 96.82 |
| Overlap, single peer | 0.66 | 18.37 | 35.98 | 37.08 | 5.54 | 37.09 |
| Overlap, private bridge | 0.63 | 23.27 | 40.60 | 85.26 | 14.62 | 85.26 |
| Current, single peer | 0.60 | 16.67 | 33.23 | 34.33 | 4.86 | 34.34 |
| Current, private bridge | 0.60 | 21.93 | 40.74 | 81.66 | 13.68 | 81.67 |

The original bridge spent a median of 63.85 ms between foreground crun exit and verified teardown. This fell to 47.25 ms with overlapping cleanup and 37.22 ms on the current build. On that build, removal started before crun exit in 20 of 20 prepared HTTP calls. The clock for every column starts at runner entry. Several operations overlap. Medians of differences use individual calls and can differ from subtracting column medians. A first byte or early exit event does not complete the request. Each task still waits for the runtime, workspace release, relay shutdown, verified link deletion where applicable and any network replenishment. The agent schedules a fresh filesystem slot, which may still be preparing when the call returns. Kernel reclamation after the last namespace reference falls outside these observations.

## Original Docker workload check

The updated release put **12/15** of the [original primary workloads](../2026-12-15-fast/score.csv) below 100 ms at the median and **12/15** below it at p95. Only the original Windows baselines over 100 ms qualified. The [previous persistent build](../2026-12-15-persistent/README.md) scored 12/15 at the median and 11/15 at p95.

[Full results](primary.csv) include two independent profiles with ten warm measurements per operation per profile and separate Docker CLI controls where applicable. These are the earlier core, parallel and three-step build workloads, including image creation, start and stop, execution, removal, parallel exec and a real uncached build. The harness checked output and exit status, inspected runtime selection, verified exported image contents and checked for residual containers. The [raw observations](primary-samples.csv) include warmups and auxiliary controls. [Resource counters](primary-resources.csv) and [profile startup observations](primary-startup.csv) are separate.

For **12/15** operations even the upper end of the nominal 95% median interval was below 100 ms. Its bounds use observations six and fifteen after sorting each set of twenty calls. The fast three-step build includes packing the Dockerfile and loading the result. The CLI comparison uses `buildx build --load`. Both disable the layer cache. Query and lifecycle controls alternate which client runs first. No command timings were subtracted.

| Operations still above budget | Original median | Earlier Fast median | Current median | Current p95 |
|---|---:|---:|---:|---:|
| `run-none` | 514.96 | 211.56 | 196.68 | 249.45 |
| `true-bridge` | 718.46 | 401.77 | 395.51 | 456.77 |
| `build-3` | 2,296.36 | 1,198.41 | 1,194.23 | 1,319.87 |

These three are a run with `--network none` that prints `OK`, a run of `true` on the default Docker bridge and a real build with three `RUN` steps. Both runs wait for container removal. The CLI controls include the cost of launching `docker.exe`. A separate `docker --version` control took 116.11 ms at the median. The 1.53 ms median for writing the three-step build archive accounts for a small part of that build.

### All original workloads and the ten later checks

The [complete scores](score.csv) use the same selections as the [previous disk comparison](../2026-12-15-persistent/score.csv). The 34 original workloads include the primary 15. The separate group of ten qualifies against the earlier Fast build before the persistent disk changes. Each operation counts once per selection. An operation qualifies only when its baseline median is strictly above 100 ms.

| Workloads | Previous median below 100 | Current median below 100 | Current p95 below 100 | Upper bound below 100 |
|---|---:|---:|---:|---:|
| Primary | 12/15 | 12/15 | 12/15 | 12/15 |
| All original | 19/34 | 19/34 | 19/34 | 19/34 |
| Later checks | 7/10 | 7/10 | 6/10 | 7/10 |

Two independent profiles ran each case ten times after warmup. [Additional observations](additional-samples.csv) cover the remaining workloads beyond the [primary run files](primary-samples.csv). Setup and warmup stay in the data with nonpositive round numbers. Each profile was newly installed. The two service and layer profiles reopened their own disks to measure image preparation after a restart. The restart itself is timed in [additional startup records](additional-startup.csv). The verified image digest was the same after every reopen. The stale prepared handle was rejected before revalidation.

The harness checked the running state of five services, binary transfers with SHA256, terminal behavior, exit status, cached layer contents and changes after an edit. A three-service Compose project checked private DNS and read a volume through its read-only mount. Network and volume checks compared object identities, labels, attachments and removal through the private Docker API. [Captured output checks](additional-checks.csv) matched all 264 commands, including warmup. The [resource counters](additional-resources.csv) also record Wisp memory and compiler activity during these runs.

Some jobs contain substantial application work. The median full exec workload was 2,240.54 ms. Hashing 192 MiB inside the guest took 1,995.00 ms and writing and hashing 1,024 small files took 190.00 ms. The inner observations use the guest uptime clock at 10 ms resolution. A 4 MiB binary round trip took 40.08 ms through an existing container and 270.23 ms with creation and removal. The [interactive table](index.html#baseline) shows which cases still take 100 ms or more.

## Startup and resources

Each cell lists two independent profile observations. Start time includes the first `ps` response. First installation also imports the WSL disk. The first four-slot image preparation uses an empty cache. None of these operations enter the warm medians.

| Build | New disk, s | Reopen, s | Prepare image, ms |
|---|---:|---:|---:|
| Original | 5.65 / 5.69 | 1.21 / 1.26 | 516.13 / 516.43 |
| Overlap | 6.20 / 5.63 | 1.26 / 1.24 | 554.46 / 536.03 |
| Current | 5.60 / 8.43 | 1.18 / 1.33 | 521.95 / 533.35 |

| Build | Peak guest MiB | Peak daemon MiB | Peak client MiB | Guest CPU s | Daemon CPU s | Client CPU s | Shell CPU s |
|---|---:|---:|---:|---:|---:|---:|---:|
| Original | 275.41 | 20.40 | 10.20 | 92.39 | 1.48 | 0.80 | 16.22 |
| Overlap | 274.50 | 20.36 | 10.21 | 91.80 | 1.81 | 0.33 | 15.70 |
| Current | 264.67 | 20.38 | 10.22 | 92.74 | 1.66 | 0.61 | 16.06 |

[Resource samples](resources.csv) cover the Wisp cgroup and three Windows processes. Guest peak includes child processes and the cgroup's page cache. It excludes other WSL workloads. CPU seconds sum counter changes around the serial and parallel blocks in both profiles of each build. These blocks include warmups and validation. There were no cgroup OOM kills. See [process and link checks](states.csv), [initial image import](preparation.csv), [startup](startup.csv) and [shutdown](shutdown.csv).

## Agent memory

Running thousands of small jobs exposed a cost invisible in a single launch. With the earlier x64 Fast build, the agent's resident memory rose even with networking off. Its number of network handles remained zero. Two diagnostic builds added counters around the Rust system allocator. Both ran the same 3,200 commands. During steady work live Rust allocations stayed around 4.0 million bytes. After pruning and 13 seconds idle they were about 2.9 million bytes with 221 live blocks in both builds. A snapshot of requested bytes measures a different quantity from resident pages.

The original executable linked Zig 0.17.1's allocator, which keeps small allocation pools across worker lifetimes. We changed how the x64 Fast agent and shim are linked. The [build command](../../../xtask/src/distro/agent.rs) now uses [Cargo's target linker setting](https://doc.rust-lang.org/cargo/reference/config.html#targettuplelinker) to select `rust-lld` and the pinned Rust target's static musl. This environment setting applies only to child Cargo. Ordinary and ARM64 builds still use Zig. The archive retains the existing static executable checks.

| Offline test, same agent throughout each row | After 400 jobs | After 3,200 jobs | Change |
|---|---:|---:|---:|
| Earlier allocator | 9,260 KiB | 22,704 KiB | +13,444 KiB |
| Current build | 3,008 KiB | 3,008 KiB | 0 KiB |

These are [uninstrumented runs](memory.csv). End-of-run resident memory for the agent fell **86.8%**. The first build failed the 8 MiB regression threshold and the final one passed. That threshold allows ordinary warm variation in this fixture. It is not a memory limit. The figures exclude Moby, containerd, the WSL VM, page cache outside this process and Windows clients.

[The independent memory series](memory-states.csv) include a second offline run, idle checks and the diagnostic builds. [Heap samples](heap.csv) are approximate snapshots every 250 ms. They count requests, reallocations, live bytes and blocks. The probes add a sampling thread and ran separately from the timing comparison. The first diagnostic process overlapped another compile. Elapsed times from these probes were excluded. The packaged binary contains no counter code.

[Stress measurements](stress-resources.csv) and [state checks](check-states.csv) show the same workload with two default and two bridged HTTP tasks in each of 600 consecutive groups. Before pruning, resident memory was 28,856 KiB with the earlier allocator and 3,020 KiB with the current build. It fell to 2,960 KiB on the current build after pruning. All 2,400 commands returned the expected port and a distinct namespace within their group. There were no out-of-memory kills. The [interruption and upgrade observations](recovery.json) come from independent guests.

## How to read the measurements

All jobs used the same Windows 11 x64 machine, on local development builds based on `23a020a`. This machine has 12 logical processors and about 32 GiB of RAM. The startup records indicate whether WSL 3.0.5.0 was already running. The PowerShell 7.6.11 resident client and Linux bundle were on G. Each throwaway profile had a new dynamic VHDX on C, checked against its archive before use, and a 2 GiB limit for Wisp's cgroup. The engine used `wisp-crun`, ordered ext4 data, barriers and active fast commits. Docker storage was persistent throughout. Each run checked for the absence of the optional RAM mounts.

- For the 19 task and control cases, timing began immediately before `Invoke-WispFast` or `Invoke-WispFastParallel` and stopped when it returned to PowerShell. All 19 used one resident client. Preparing arguments, checking results and writing the sample file were outside that timer. The Docker controls used Moby's default bridge and waited for removal. Separate Windows `docker.exe` timings in the [original workload check](#original-docker-workload-check) have their own columns. The wider suite also timed terminal exec through `docker.exe` as a control.
- Each guest imported the checked Alpine 3.25.0 minirootfs as `alpine:latest`. The fixture started a Docker service on ports 18181–18184 with four listeners. Each one responded to `GET /ok` with `reply-PORT`. Tasks ran `/bin/sh -ec 'exec wget -qO- "http://$WISP_PEER/ok"'` against the selected loopback publication. Docker HTTP used the same service's bridge address. All responses and exit codes were checked, including the four distinct replies in every parallel group. Echo printed `OK`, and `true` returned no output.
- We prepared four filesystem slots per guest. Default peer jobs and bridge jobs can each take one previously unused network. `--fresh-network` bypasses this reserve. By-tag commands resolve a local image tag on every call. The HTTP comparison with `docker run --rm` is an application control, since the task has a different identity, network and lifecycle.
- Each measured profile ran 17 serial cases in shuffled order, then two four-job groups in alternating order. Each set of three builds used the same shuffle. The first set ran original cleanup, overlapping cleanup and the final build in that order. The second set reversed the order and used a different shuffle. Each block began with two warmups followed by 30 measured rounds. Setup, first calls and warmups remain in the data with `round <= 0`. There was no trimming or subtraction.
- Results combine 60 observations per operation per build. The median averages the two middle observations and p95 uses nearest rank. The nominal 95% median intervals in [summary.csv](summary.csv) use the binomial order statistics. They describe the spread of repeated calls on this PC. Adjacent calls can be correlated and there are only two independent guest installations per build in this comparison. The threshold uses unrounded milliseconds.
- [Compiler samples](compilers.csv) record counts of Windows `cargo`, `rustc`, `link` and `cl` processes at each round boundary. These checks cannot exclude other host work. The first comparison, before changing the allocator, remains under `early-ordered` and `early-overlap`. Two exploratory instrumented runs of 20 and 30 rounds overlapped compiler activity. They remain under `diagnostic`. Neither set enters the main comparison. All groups, including the compiler diagnostics, retain their own statistics.

## Repeat the comparison

Use a dedicated [persistent Fast disk](../../fast.md#persistent-fast-disk) with local Alpine in PowerShell 7.4 or newer. Leave the private ports 18181–18184 free. Run the scripts from the Fast worktree root. [Measure-TaskPeers.ps1](Measure-TaskPeers.ps1) emits timings for the 19 cases. It prepares the image and removes its own service. [Measure-TaskMemory.ps1](Measure-TaskMemory.ps1) independently checks the agent's resident memory over 3,200 jobs. These scripts leave the profile running and its prepared images in place.

```powershell
$bench = '.\docs\benchmarks\2026-12-15-peer'
$rows = & "$bench\Measure-TaskPeers.ps1" -Rounds 30 -Seed 73267
$rows | Where-Object Round -gt 0 | Group-Object Work | Select-Object Name, Count
& "$bench\Measure-TaskMemory.ps1"
```

The second measured order used seed 73268. The published commands reproduce the warm workload. The lab also created a new disk for every installation, sampled resources between blocks, checked cleanup, and used separate profiles for tracing and recovery. Cold costs depend on the machine and cache state.

## Functional checks

On fresh profiles of the new build we verified the following cases independently of the timed workloads.

- **Access.** Both network modes reached the intended port using a prepared image or tag. Another listening port, task-local loopback and an unrelated address did not reach it. The offline job had no `WISP_PEER` and could not open a client socket. The job had UID 65534, no capabilities, seccomp filtering, no new privileges, no Docker socket and no default route.
- **Transfers.** In each of four modes a task fetched eight binary responses concurrently and verified each digest. All 32 replies contained 1,048,580 bytes, including NUL and non-UTF-8 values. The job hashed the data internally and printed a small result, keeping the console output limit intact. Removing the service caused both client modes to fail as expected.
- **Failures.** Bad options, a missing executable, output beyond 64 KiB, a ten-second timeout during a live HTTP request and a stale image handle all produced errors. A later request succeeded. The binary check delivered exit 23 and different stdout and stderr including NUL and `0xff`. A job that closed both output streams and then slept could still fetch a reply.
- **Cleanup.** The harness inspected the engine namespace, per-task cgroups, runtime state and network handles. Only crun's static entries `.cache` and `.empty-directory` are exempt from the runtime directory check. Each full reserve held three namespace descriptors across the two modes. Prune returned it to zero. All profiles ended with no fixture containers. The harness removed its test registrations and temporary homes.
- **Recovery.** A named-volume write used `dd conv=fsync`. We read it back through a read-only mount after normal restart and in a separate run after forcibly interrupting only the throwaway guest while an HTTP task was waiting. That request failed, the daemon recovered automatically and a fresh preparation restored both modes. The interrupted run retained the service identity. This exercises guest interruption on one machine. It cannot establish physical power-loss behavior.
- **Upgrade.** A disposable profile created with the [previous persistent build](../2026-12-15-persistent/README.md) was reopened with the new host and guest. The release digest changed. WSL registration, image ID, container ID and the flushed volume contents survived. Old preparation was refused. Preparing again restored both modes. The [captured errors](stale-handles.json) identify the missing preparation after pruning, restarting, interrupting and upgrading the guest.

## Try it locally

[Start the persistent profile and make Alpine available](../../fast.md#persistent-fast-disk) in PowerShell 7. The example uses a free port inside the profile, prints `ready` and removes just its own test container. It does not expose a Windows port.

```powershell
$server = 'peer-demo-' + [guid]::NewGuid().ToString('N')
$serve = @'
cat >/tmp/reply <<'SH'
#!/bin/sh
cr=$(printf '\r')
while IFS= read -r line && [ "$line" != "$cr" ]; do :; done
printf 'HTTP/1.0 200 OK\r\nContent-Length: 5\r\n\r\nready'
SH
chmod +x /tmp/reply
exec nc -n -lk -p 8080 -e /tmp/reply
'@
Invoke-WispFast forward run -d --init --name $server --pull=never -p 127.0.0.1:18080:8080 alpine sh -ec $serve.Replace("`r","")
if ($LASTEXITCODE -ne 0) { throw 'Server start failed' }
try {
    $id = Invoke-WispFast task prepare alpine
    if ($LASTEXITCODE -ne 0) { throw 'Image preparation failed' }
    $fetch = 'exec wget -qO- "http://$WISP_PEER/health"'
    Invoke-WispFast task run --prepared --peer 18080 $id '--' /bin/sh -ec $fetch
    if ($LASTEXITCODE -ne 0) { throw 'HTTP request failed' }
} finally {
    Invoke-WispFast rm -f $server | Out-Null
}
```

Add `--bridge` before `$id` for the separate bridge. See [the task limits and port permissions](../../fast.md#one-private-tcp-peer) before choosing a service.
