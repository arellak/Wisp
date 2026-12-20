# Wisp 0.3.1 on Windows 11 x64 and WSL 2

> [!WARNING]
> Wisp v0.3.1 is still unstable. Back up your data and use a disposable test environment. See the [release notes](https://github.com/arellak/Wisp/releases/tag/v0.3.1) before installing.

Tested 20 December 2026 on a single development machine. The package is [Wisp-0.3.1-x64.msi](https://github.com/arellak/Wisp/releases/download/v0.3.1/Wisp-0.3.1-x64.msi) from [7ce290b](https://github.com/arellak/Wisp/commit/7ce290b47a1cf2c276698b40226390747a48e036). See the [SHA-256 checksum](https://github.com/arellak/Wisp/releases/download/v0.3.1/Wisp-0.3.1-x64.msi.sha256) and [CycloneDX inventory](https://github.com/arellak/Wisp/releases/download/v0.3.1/Wisp-0.3.1-x64.cdx.json). This build is unsigned. Automatic updates are disabled. The installer upgrades an existing Wisp app in place. The normal launcher uses standard Wisp. [The experimental performance profile](https://github.com/arellak/Wisp/blob/v0.3.1/docs/fast.md) runs separately from PowerShell and uses a persistent disk.

Open [index.html](index.html) from a local checkout to explore the Docker Desktop comparison, Wisp restart trials, idle readings and USB and NVMe timing distributions. The charts work offline. The tables and CSVs below contain the same measurements.

For a separate three-run comparison of standard Wisp with the saved Docker Desktop 4.26.1 results, see [Windows memory and 1 GiB image build charts](docker-desktop.md) and [run data](docker-desktop.csv). The Docker Desktop session was recorded on 12 December 2026.

## What changed

The long bind-mount test on 0.3.0 ran out of file descriptors and could no longer accept new engine connections. Wisp 0.3.1 kept the engine responsive, and the same Compose stop took 550 ms. Over three shorter trials per version, median engine stop time fell from 4.73 s to 164 ms. Restarting still took about 1.3 s.

## Large Windows bind mounts

Standard Wisp ran a [two-service Compose fixture](https://github.com/arellak/Wisp/blob/v0.3.1/crates/wispd/tests/relay_wsl/watch_pressure.rs) with five bind mounts. The data tree contained 256 directories with 80 shards each. Both Alpine processes handled TERM promptly. Each trial used a fresh disposable engine, an isolated network and a 2 GiB engine limit. The only change to each standard guest archive for the tests was a launcher that gives the agent a private network namespace.

### After 110 seconds

| Observation | 0.3.0 | 0.3.1 |
|---|---:|---:|
| Open agent descriptors, limit 10,240 | 10,240 | 290 |
| Failed socket accepts from descriptor exhaustion | 1,179 | 0 |
| Missed engine samples | 49 | 0 |
| Compose stop | Timed out at 25 s | 549.57 ms |
| Engine stop | Unreached | 186.28 ms |
| First docker ps after stop | Unreached | 1222.52 ms |

The new release pinned 262 directories. A Windows save in the web service's ordinary source directory produced an inotify event in the container during this run. Very large trees receive partial watch coverage. A development server that needs changes deep in those trees may need polling. The 25 s deadline sets a lower bound for the old stop time. A different application can still spend its configured grace interval handling TERM.

### After six seconds

All times include the call returning to its client. Three independent trials per version ran sequentially, with 0.3.0 first. The timer for stop starts six seconds after Compose up returns, even if directory scanning is unfinished. The table gives medians in milliseconds. The first `docker ps -aq` includes restarting the engine and listing both stopped containers. These small samples show the scale of the effect. Small differences can be noise.

| Operation | 0.3.0 | 0.3.1 | Change |
|---|---:|---:|---:|
| Compose up | 2881.46 | 932.90 | 67.6% shorter |
| Compose stop | 511.61 | 450.09 | 12.0% shorter |
| Engine stop | 4725.06 | 164.15 | 96.5% shorter |
| First docker ps after engine stop | 1256.90 | 1297.48 | 3.2% longer |

| Version | Run | Compose up | Compose stop | Engine stop | First docker ps | Carrier timeout |
|---|---:|---:|---:|---:|---:|---|
| 0.3.0 | 1 | 4926.50 | 511.61 | 3204.35 | 1250.26 | No |
| 0.3.0 | 2 | 2881.46 | 547.77 | 5601.93 | 1256.90 | Yes |
| 0.3.0 | 3 | 2879.59 | 474.87 | 4725.06 | 1415.49 | No |
| 0.3.1 | 1 | 932.90 | 450.09 | 164.15 | 1286.26 | No |
| 0.3.1 | 2 | 1001.95 | 420.02 | 172.90 | 1297.48 | No |
| 0.3.1 | 3 | 889.71 | 478.84 | 151.77 | 1430.15 | No |

[Standard trial data](standard.csv) includes the observed wait between Compose up returning and Compose stop starting. A blank field indicates an operation that did not finish or a metric that was not recorded. All three 0.3.0 runs completed the short timing sequence but failed the subsequent check for a bounded watch report and healthy samples. The older agent did not report partial coverage. Its second run also logged a transport timeout. All three 0.3.1 runs passed. First installation and WSL registration are excluded.

In the 0.3.1 trial with the median restart time, the client returned after 1,297 ms. The Linux agent connected at 359 ms, containerd was ready at 504 ms and dockerd was ready at 1,197 ms. The first engine response arrived at 1,221 ms. The small increase in total restart time is within the spread of both sets of runs. The [standard warm start budget](https://github.com/arellak/Wisp/blob/v0.3.1/docs/adr/009-resource-budget.md) is 3 seconds.

## Why an idle engine still uses memory

We waited ten seconds after each 0.3.1 restart with both containers stopped and took the last three engine readings. Across [nine samples](idle.csv) from the short trials, median engine memory was **198.04 MiB** and median CPU use was **0.152% of one core**. The first interval after stopping containers can still include teardown work.

The median working set after subtracting inactive file cache was 49.14 MiB. File-backed memory was 163.3 MiB and anonymous memory was 30.68 MiB. These values overlap. The 198.04 MiB total is 207.7 MB in decimal units. This short post-restart sample measures a different state from the [five-minute idle budget](../../benchmarks.md#results-against-the-adr-009-budgets) or Windows daemon memory with the engine stopped. The CSV also contains samples from 0.3.0 and the long trial of 0.3.1 for comparison.

In two isolated VS Code 1.151.0 profiles with Container Tools 2.5.3, the Containers view requested a live list on opening and again after about 60 seconds. With a 15-second idle timeout, the engine stopped between lists. It stayed stopped for 88 seconds after hiding the sidebar. A one-minute refresh can keep a five-minute idle timer from expiring. A separate offline test confirmed that simple GET and HEAD pings could continue across an idle stop without waking the engine. Twenty simultaneous Docker clients shared a single launch in each of three runs. With a 15-second idle timeout, the engine stopped 16.11 to 16.17 seconds after the last live request.

## Persistent storage in the optional performance profile

The same packaged client and agent ran on two new, offline profile disks. Both profiles retained a named volume across a clean stop and restart. Each performed a Docker import, container runs, network checks, a prepared task, and a local build with COPY and RUN. The timed cases were selected from [earlier medians above 100 ms](https://github.com/arellak/Wisp/blob/v0.3.1/docs/benchmarks/2026-12-16-fast/summary.csv). All five medians remained above 100 ms on both profiles. One individual call out of 200 finished below 100 ms, a USB bridge disconnect at 97.69 ms.

| Operation | USB median | USB p95 | USB below 100 ms | NVMe median | NVMe p95 | NVMe below 100 ms |
|---|---:|---:|---:|---:|---:|---:|
| Run and remove, network off | 272.25 | 284.89 | 0/20 | 129.68 | 142.80 | 0/20 |
| Run and remove, default bridge | 426.47 | 447.63 | 0/20 | 280.28 | 316.33 | 0/20 |
| Disconnect bridge | 134.52 | 161.15 | 1/20 | 124.09 | 157.07 | 0/20 |
| Uncached three-step build, network off | 1068.43 | 1113.76 | 0/20 | 434.54 | 457.78 | 0/20 |
| Uncached three-step build, default bridge | 1604.59 | 1700.75 | 0/20 | 904.94 | 952.74 | 0/20 |

Timing columns are in milliseconds. [Download the raw timings](storage.csv). Round 0 is a warm-up and excluded. Each row has 20 timed calls on each profile. Median averages the middle two samples. The nearest-rank p95 is the 19th sorted value. All 200 timed calls passed. We verified container cleanup, network attachment and detachment, peer DNS, and the contents of every built image. The default bridge was internal to the test network. No external pulls, RAM disks or changes to durability settings were used.

USB ran first. Both the profile directory and its small build context moved to NVMe for the second run. Each used the same release executables on the workspace drive. This is a comparison of profile locations on this PC. Scheduling, warm caches and other system activity can also affect the difference. These single-machine results cannot establish an improvement between Wisp releases. The installed PowerShell module defaults to a profile under local app data.

## Verification and limits

- The full repository check passed with 1,946 workspace tests, 44 ignored by default, both selected WSL integration cases and dependency checks. A separate Linux agent run passed 45 focused tests. All 25 agent acceptance checks passed.
- The MSI passed ICE and decompilation checks. The administrative extraction matched the stage byte for byte. All 16 packaged files passed independent inventory checks. Both guests reported Wisp agent 0.3.1 at the tagged commit. All seven Windows executables started and returned their versions.
- The optional packaged Wisp runtime passed its disposable WSL test. The experimental guest passed the separate task suite. The source tree of [the main merge](https://github.com/arellak/Wisp/pull/316) matches the installer tag exactly.
- The installer was built and extracted locally. Installation, upgrade, sign-in and uninstall on a clean Windows profile remain untested here.
