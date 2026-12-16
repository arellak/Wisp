# Measurement notes

[Read the results](README.md) · [Explore individual cases](index.html) · [Check the artifact hashes](harness/versions.json) · [See the run order](harness/matrix.json)

## What is being compared

This is a rerun with three sets of already built x64 binaries. The main question is how much changes if you keep invoking `docker.exe` as usual. The second question is what you gain by using the persistent Fast client. The third is what happens inside the engine if you bypass both command-line clients.

| Path | Wisp guest | Runtime | Client |
|---|---|---|---|
| Stock | 0.1.1 at `827cbf98c20d` | Standard containerd shim, runc | Docker CLI |
| Custom | 0.2.0 at `1d3653c6db31` | Earlier Wisp shim, runc | Docker CLI |
| Fast CLI | 0.3.0 at `23a020aa0549-dirty` | Wisp shim, crun | Docker CLI |
| Fast resident | Same Fast build | Wisp shim, crun | `Invoke-WispFast` and `Invoke-WispFastParallel` |

The two older releases have the same app version. Host and guest hashes identify the builds. The MSI hashes are provenance only. No installer ran. Fast includes local changes, so a Git revision alone cannot reproduce those binaries. [Version pins](harness/versions.json) cover the executables, Fast module, guest archives and prepared disk. The harness verifies the actual parent of a live container's init against the corresponding shim hash in the guest manifest. The [profile ledger](data/profiles.csv) records that hash, the selected runtime, every profile's start and end times and the number of unscored observations.

All paths use Moby 29.10.2, overlay2, the same local Alpine 3.25.0 x86-64 root filesystem archive, a 2 GiB Wisp cgroup limit for the measured workloads, Hyper-V sockets and persistent Linux storage. The Docker executable, Compose and Buildx files have identical hashes. The standard Docker CLI measurements use the same files at the same paths. We verify the guest release, Docker server, default runtime, storage driver, private network, cgroup limit, ext4 ordered data mode and write barriers. The Fast disk has active ext4 fast commits. Docker's store is on disk. All paths start from an isolated profile, with their own Docker configuration, home, pipes and disposable WSL distribution. Each profile is torn down before running the next.

### System and limits

The [test machine](harness/platform.json) has a Ryzen 5 3600 with six cores and twelve logical CPUs and about 32 GiB of RAM. Windows 11 Pro build 26300.10248 runs WSL 3.0.5.0 with Linux 6.18.58.1-1. The profiles, build contexts and Windows bind fixture are on the internal NVMe SSD. The shared CLI and plugins are on a USB volume. Stock and Fast host binaries live on that volume, the custom host binaries on the NVMe drive. The different host locations can affect executable launch times. This comparison cannot separate that effect from the changes in Wisp.

No global WSL settings, host power plans, CPU affinity or caching policies were changed. The VM was allowed to stay running. The tests never shut down the shared VM, installed a distro for regular use or benchmarked against an existing engine. The network namespace is private. The old releases predate Fast’s isolation option, so a wrapper calls `unshare -n` and enables loopback inside each temporary namespace before executing the hash-checked original agent. This can add startup work on the old releases. Host name injection and UDP forwarding are disabled. All measured profiles use nftables, overriding the older releases’ iptables default.

This is an offline engine and client comparison. Internet pulls, a first install of a Windows application, GUI rendering, desktop integration and real-world egress are outside its scope. Local image import, cache misses and local HTTP are measured explicitly. Any local HTTP service is confined to the guest. The clean-restart test verifies saved data after normal shutdown. It cannot establish behavior under sudden power loss.

## Order, samples and scoring

The [plan](harness/matrix.json) covers 32 profiles. The main comparison uses 16 of them in four balanced waves, with a different temporary home and WSL guest per cell. Every path runs in every position once. Each possible handoff from one path to a different one occurs exactly once within waves. Uncontrolled Windows load and the WSL VM's caches can still change. Guest order is balanced, while workload blocks stay in the same order within each guest.

| Wave | First | Second | Third | Fourth |
|---|---|---|---|---|
| 1 | Stock | Custom | Fast resident | Fast CLI |
| 2 | Custom | Fast CLI | Stock | Fast resident |
| 3 | Fast CLI | Fast resident | Custom | Stock |
| 4 | Fast resident | Stock | Fast CLI | Custom |

Every primary timing has at least one warmup, then six measured trials per profile for 24 observations per path. Zero and negative rounds are warmups, preconditions or first-use checks retained in [samples.csv](data/samples.csv). Warmup count depends on the case. Each four-way batch counts as a single elapsed observation. API phases, guest-only sections and archive packing are nested in larger timings. The total row count includes them, so adding every recorded duration would double-count work. No outlier removal, fastest-of-N selection or subtraction of process startup was used.

- A **median** averages the two middle observations for even sample counts. **p95** is sorted observation `ceil(0.95 × n)`. For 24 calls, that is the second slowest. A p95 under 100 ms therefore allows one deadline miss. With smaller samples p95 can be the maximum. Use the per-call counts and wave medians alongside these estimates.
- The [historical list](harness/baselines.csv) comes from the earlier December 15 scorecard. It has 15 primary workloads, 19 further workloads and ten subsequent checks, each originally above 100 ms. The latter ten used earlier measurements of Fast. Nine have common Docker operations. Preparing a saved Fast task after restart has no counterpart in the old engines. That leaves **43 shared cases**. The first 15 are a subset of the 34. We also show the stricter score excluding the memory snapshot and alternative build path.
- The headline further requires the rerun stock median to be **above** 100 ms. A case passes if its unrounded current statistic is **below** 100 ms. The reference set stays fixed for comparisons to either older version. Extra commands, transfer rates, component times, startup, CPU and task timings stay outside this historical count. Select *All command cases* in the viewer to see those command controls.
- Time saved is `100 × (1 − current / reference)`. A positive figure in the CSV reduction fields means less elapsed time. The viewer labels changes as elapsed time deltas, where a negative number means less time. Ratios within ±5% are described as close. That band is a reading aid, with no claim of statistical significance.
- The aggregate reduction uses the geometric mean of the per-case ratios. Each operation gets equal weight. [effects.csv](effects.csv) also gives the median ratio across cases and the hypothetical elapsed time if you did each operation once at its median. Neither represents a measured user session. Long builds can dominate a sum, while multi-fold differences on short commands have more influence on the geometric mean.
- [Wave medians](waves.csv) and [paired differences](differences.csv) show whether changes repeat across independent profiles. Treat the six trials in a guest as related. Four waves give a descriptive range, insufficient for precise claims about population tails. Compiler overlap is tracked at roughly one-second intervals. The sensitivity column drops complete blocks with a sampled compiler process. All headline times still include those trials. The check cannot rule out every kind of background work.

## Workload details

**Command timers** start immediately before launching the process or calling the open PowerShell client. They include obtaining output and completion status. Prepared argument lists, fixture setup, CSV writes and subsequent validation are outside. Repeated commands that require Wisp status use a new `wisp.exe` process. The official `docker --version` control has no resident equivalent. Full command lines and output assertions are in the [harness](harness/README.md).

| Group | Timed work and checks |
|---|---|
| Core | List and inspect, create with networking disabled, start, exec, inspect the runtime, stop, remove, and complete one-shot echo and true commands with and without a Docker bridge. Exit state and returned IDs are checked. |
| Parallel | Four execs into a running holder, four one-shot runs without networking and four on a bridge. Time through the final result. Every expected output and exit is checked. |
| Services | Five live Alpine containers, list, memory snapshot, pause, unpause, restart and a CPU and filesystem job. The latter hashes 192 MiB and writes 1,024 small files. Guest components use Linux uptime resolution. |
| Networking and volumes | Create, attach, detach and remove bridges, create a container on a named network, reuse another container’s namespace, create labeled and anonymous volumes, create with no-copy storage. Inspect the resulting objects. |
| Compose | Wait for three services, read a shared file by exec and tear down with volumes. Verify private DNS, runtime, content, and cleanup. The resident route still invokes the real Compose plugin. |
| HTTP | Fetch a checked response over Docker’s bridge, issue four requests in parallel containers and run comparable echo and true controls. |
| Storage | Separate bridge lifecycle phases. A batch inside an existing container performs 24 small writes, each with `conv=fsync`. Read back the nonce values and verify the volume through a read-only mount. Device and journal deltas include the enclosing verification work. |
| Binary and transfers | Check 4 MiB round trips through pipes and files, an interactive terminal, 16 MiB stdin and stdout, 200,000,000 bytes stdout and 32 MiB reads and synchronized writes to a Linux volume and Windows bind. Check sizes and digests where applicable. Rates include the full container lifecycle and use median per-call throughput. Only the decimal case uses MB/s. |
| Builds | Build the same three uncached RUN steps with default networking, then offline. Check all three outputs. A separate Dockerfile writes a fresh random 64 MiB layer inside the build, reuses it, then edits a small late input. Verify the layer digest, payload and size. |
| Direct API | The same Python HTTP client opens a fresh named pipe per call. Check request, response, frame contents and final exit. Same-container and distinct-container batches of 1, 2, 4 and 8 use a release barrier. Report time through the last job including retries to obtain the final status. |

The resident **stats** request reads one memory snapshot. Docker also collects samples needed for a CPU rate. This can change the time to obtain memory substantially. It does not show that Fast can obtain the same CPU interval faster. The resident **build** path creates a tar from the local directory inside the timer and uses Fast’s build API. The CLI uses `buildx build --load`. Contents are verified on both paths. Timings for archive preparation alone are diagnostic. Those five full build cases include an extra offline control outside the historical score.

The API one-shot control runs `true` with an init process and uses explicit create, start, wait and delete requests. The ordinary Docker one-shot tests use `--rm`. These are complementary operations with different orchestration. Avoid treating the gap between them as pure CLI startup. A second direct API series in the resident guest is a replication with an idle resident client in the background.

## Separate measurements

**Tail latency.** We selected nine commands after seeing a Fast CLI p95 more than 5% above stock in the main comparison. They list containers, images and volumes, inspect an image, remove a stopped container, list five running containers, unpause a container, create a network and create an anonymous volume. The [follow-up](harness/repeat.ps1) runs stock first and Fast CLI second, each in one fresh profile. Each case has a round-zero warmup and 100 measured calls. The p95 is the 95th sorted call. This checks whether the slow responses recur in a longer run. The cases were selected from the first results and each path ran only once, so order and background load can still affect the comparison. The original measurements and scores stay unchanged.

**Whole workflows.** A separate stopwatch measures the full script on a ready engine, including preparing commands, consuming output and checking each reply. Eight additional profiles run the paths in opposite orders, with a warmup and ten measured rounds per profile. The inventory issues five consecutive calls to list containers, images, networks, volumes and inspect Alpine. A container session runs nine commands. It creates and starts a container, checks its runtime, uses three execs to write, read and remove a unique value, stops the container, checks the exit code and removes it. The bridge and network-off sessions perform identical work except for network selection. Workflows are auxiliary evidence and are excluded from the 43-case score.

**Startup.** Before importing the image, start the private profile, stop it, reopen it once and then repeat six times. The measured warm reopen starts immediately before launching `wispd` and includes the first successful `docker ps`. The resident measurement starts in an already loaded PowerShell module and includes launching the profile, opening the resident client and receiving the first list. `start_ms` marks either control-pipe availability or the module returning. Use `ready_ps_ms` for comparisons. Component timestamps in [startup.csv](data/startup.csv) are cumulative from engine start as reported by Wisp. Medians of separately measured phases need not add up. The last warm session contains the whole suite, so its stop time is excluded from the empty-guest shutdown summary.

The older releases first import a tar and install the isolation wrapper externally. Fast’s first module call prepares the disk. First-launch rows are retained for audit only. These timings cover warm profile reopens. They cannot establish cold VM startup or automatic wake latency.

**Resources.** One additional profile per path settles for 10 seconds after the Alpine smoke test. Six 10-second windows follow, with one sample per second including both endpoints. They cover an empty engine, 1, 5 and 20 sleepers, a 64 MiB shared-memory allocation and a half-core CPU job. Each state has a single window, so treat these as short snapshots. The summaries use the median for memory, the maximum for peak counters and the change between endpoints divided by elapsed time for CPU. Guest and process CPU percentages use one logical processor as the denominator. Windows host load uses all logical processors and includes other applications. Windows private working set covers `wispd.exe` on every path and reports the extra `wisp.exe` client separately on Fast resident. A blank client field means no resident process. Guest memory includes file cache. Linux RSS, supervisor PSS and cgroup counters overlap. The main-suite CPU totals include setup, checks and warmups within workload blocks and exclude short-lived CLI processes, plugins and the PowerShell host. Disk length is logical VHDX file length, which can differ from allocated host space.

**Fast-only jobs.** Two Fast resident profiles each run 12 measured rounds after warmup, for 24 observations per case. Caches are pruned only in the task fixture for cold task tests. Alpine remains local in Docker. Tag lookup, prepared digest, a private TCP peer, optional bridge, on-demand network construction, and four jobs in parallel have separate rows. After clean restarts, saved-image verification and the first prepared command are measured after the engine is ready. Job output and exit status, namespace cleanup and stale-handle rejection are checked. A task lacks the Docker container identity and lifecycle. Its timing cannot count as a Docker result.

**Persistence.** After the six windows, each resource profile checks saved state across one clean engine restart. The [fixture](harness/persistence.ps1) verifies image, container and network IDs, reads back a flushed file, checks read-only volume access and resolves a network alias. One restart per path is a correctness check. It cannot establish crash durability or a recovery-time distribution.

## Audit trail

- [Raw timings](data/samples.csv), [per-path distributions](summary.csv), [historical score](scores.csv), [throughput](throughput.csv) and [within-profile pairs](within-profile.csv).
- [Measured profiles](data/profiles.csv), [phase counters](data/stages.csv), [block boundaries](data/blocks.csv), [host samples](data/host.csv) and [estimated CPU totals](suite-resources.csv).
- [Startup](data/startup.csv), [shutdown](data/shutdown.csv), [resource windows](data/windows.csv), [raw resource samples](data/memory-samples.csv) and [saved-state checks](data/persisted.csv).
- [Measurement plan](harness/matrix.json), [excluded attempts](attempts.md), [reproduction guide](harness/README.md) and [checksums](SHA256SUMS).

UTC values in the timing files are recording times. Several API sub-timings are emitted together after completing a lifecycle. The profile clock measures wall time around the dedicated PowerShell process. Elapsed times in the analysis come from monotonic timers or process and cgroup counters. Raw terminal output, private paths, volatile endpoint names and guest identifiers are deliberately omitted.
