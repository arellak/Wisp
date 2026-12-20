# Recheck the comparison

Run the following commands in PowerShell from the report directory. Verification uses only Python 3.12 and the saved measurements. It runs without a network or WSL.

```powershell
python -B harness/verify.py
```

The verifier checks SHA-256 on LF-normalized text, the program and guest identities, trial counts and order, resource guards and command routes. It recomputes `summary.csv`, compares all numbers embedded in `index.html` and prints the three area summaries. To print those summaries again, use `python -B harness/focus.py`. [areas.py](areas.py) fixes the membership of each set. Advance selection uses workload names. The over-100 ms filter uses this run's measured previous Fast medians.

Use `python -B harness/overhead.py` to summarize resource use or `python -B harness/compare.py . --template harness/template.html` to regenerate the CSV and HTML. The optional `node harness/browser.cjs .\index.html` opens Chromium offline with Playwright, checks both screen widths, recomputes scores and area reductions, exercises filters and opens the raw data. Set `WISP_REPORT_PLAYWRIGHT` to a local Playwright module if needed.

## Repeating the live experiment

These commands start real WSL workloads. Use a Windows x64 test host with the prerequisites in [platform.json](../data/platform.json), PowerShell 7.6, Python 3.12 and a temporary directory on C. Keep at least 30 GiB free on the local volumes, more than 6 GiB of physical and commit headroom and no compilers running. Run only one comparison at a time. The machine was available for normal background work. The wrappers check headroom, isolate the engine network and identify the test profile and its daemon before cleanup.

The two original development snapshots share the same source revision ID. Their hashes in [artifacts.json](../data/artifacts.json) identify the exact inputs. This repository includes the timings and scripts. Exact replay requires separate copies of the original local binaries. For a new experiment use fresh snapshots and update the identity maps for those builds.

1. In each snapshot put `wisp.exe` and `wispd.exe` in `target/release` and the matching `Wisp.Fast.psm1` in `crates/wisp-cli/src/fast`. Put the matching Fast archive, manifest, disk and digest files in `dist/fast`. Each snapshot's `versions.json` needs a `fast` member containing `distro`, `runtime`, `files` and the build's `commit` string. This is the format in [the previous study](../../2026-12-15-three-way/harness/versions.json).
2. In the shared worktree keep the matching bundled Docker client in `dist/bin` and its two plugins in `dist/cli-plugins`. Place the pinned `alpine-minirootfs-3.25.0-x86_64.tar.gz` in `.cache/downloads`. All binaries and fixtures must match their hashes. The shared scripts come from [the previous harness](../../2026-12-15-three-way/harness).
3. Supply the paths to those roots as `$before`, `$after` and `$shared`. Set `$scratch` to a fresh workspace for results. The following loop keeps the two engines apart and reverses the order within the middle pairs.

```powershell
$replay = Join-Path $scratch 'replay'
$results = Join-Path $scratch 'results'
python -B harness/prepare.py $replay
if ($LASTEXITCODE) { throw 'Failed to prepare workload scripts' }
$blocks = 'core,parallel,services,api,network,compose,ioextra,http,transfer,builds,layers,workflow,requests,ports,communication,livecase,natural,copyfile,ioarchive,persistence,tasks,peers,cycle'
foreach ($wave in 1..4) {
    $order = if ($wave -in 1,4) { 'before','after' } else { 'after','before' }
    foreach ($side in $order) {
        $profile = if ($side -eq 'before') { $before } else { $after }
        python -B "$replay/run.py" --label "bench-$wave-$side" --edition resident `
            --blocks $blocks --rounds 6 --reopens 1 --seconds 1 --seed $wave `
            --firewall nftables --edition-root $profile --fast-root $shared --results $results
        if ($LASTEXITCODE) { throw "Failed profile $wave $side" }
    }
}
$report = Join-Path $scratch 'comparison'
python -B harness/collect.py $results "$report/data" ../2026-12-15-three-way/summary.csv
if ($LASTEXITCODE) { throw 'Incomplete or invalid run' }
python -B harness/compare.py $report --template harness/template.html
if ($LASTEXITCODE) { throw 'Comparison failed' }
python -B harness/focus.py $report
```

`prepare.py` refuses an existing replay directory. Each `run.py` invocation also refuses an existing result label. An incomplete or invalid run needs investigation and a clean replacement. Keep raw logs private. They can contain local paths and guest names. Only normalized results belong in the public report.

## Separate archive experiment

The second experiment holds the engine fixed while alternating the two clients. Read the collected results with `python -B harness/archive_control.py`. It uses [96 more measurements](../data/archive-clients.csv) and leaves the main suite unchanged.

For a live replay use the same shared worktree, profile fixtures and guards. Put the two original snapshots in `$scratch/before` and `$scratch/round2`. Give each snapshot its original `versions.json`. Use a fresh replay directory.

```powershell
$cross = Join-Path $scratch 'cross'
python -B harness/prepare.py --archive-control $cross
if ($LASTEXITCODE) { throw 'Failed to prepare archive control' }
foreach ($test in @('before-1','round2-1','round2-2','before-2')) {
    $snapshot, $seed = $test.Split('-')
    python -B "$cross/run.py" --label "cross-x-$test" --edition resident `
        --blocks crossover --rounds 12 --reopens 0 --seconds 1 --seed $seed `
        --firewall nftables --edition-root "$scratch/$snapshot" --fast-root $shared --results $results
    if ($LASTEXITCODE) { throw "Failed archive control $test" }
}
```

Put a copy of the matching `artifacts.json` in the new report's `data` directory, then run `python -B harness/archive_control.py $report --collect $results`. Each profile verifies both Windows executables by hash, starts both clients pointed at its private daemon and sends a distinct payload for each invocation. Inspect and run checks follow each timed build. Position alternates within each profile. The second profile for each engine flips which client gets each deterministic payload. Each profile uses its own engine.

The [Windows transfer control](../data/windows-pipe.csv) uses the same clients, a fixed-size archive and a local test receiver. For this check `$scratch` must be a directory immediately inside `.cache` in the shared Fast worktree. Copy `harness/pipecheck.ps1` directly into `$scratch` beside the two snapshots. Run `pwsh -NoLogo -NoProfile -File "$scratch/pipecheck.ps1" -Label pipe-control-2 -Rounds 24`. It checks every byte by SHA-256 and uses a unique, current-user-only Windows pipe. It never submits a real build. The published CSV excludes the two warm-ups and uses decimal points.
