# Reproduce the comparison

The published CSVs can be examined on another computer. Replaying a guest requires the specific verified Windows builds on the original test host. The scripts do not install dependencies, update Wisp or register a permanent distribution.

## Verify the published numbers

From the report folder with Python 3.11 or newer, run the following command first. It checks every file against the SHA-256 manifest, then independently recalculates the trial counts, medians, p95s, deadline scores and relative changes. It also checks that the offline HTML contains exactly the same observations as the CSVs.

```powershell
python -B harness/verify.py
```

To regenerate the standalone page and the derived statistics in a **copy** of the report, leave `data/` in place and run the following commands. These steps need only the Python standard library. The output folder defaults to the parent of `harness/`. The optional browser check uses a local installation of Playwright Core with Chromium. The page itself has no runtime dependencies.

```powershell
python -B harness/render.py
python -B harness/verify.py
node harness/browser.cjs index.html
```

`render.py` regenerates the data summaries, operations table and offline view. It leaves the written conclusions and raw data untouched. `browser.cjs` uses headless Chromium in offline mode. It can also use an installation specified by `WISP_REPORT_PLAYWRIGHT`. It writes temporary preview images in its own folder, so run this optional UI check in a scratch copy. The files are intentionally plain text to make the measurements easy to inspect.

## Full live replay on the test PC

Only use this part when you intend to run WSL workloads. It creates a new, temporary engine for each requested label. These instructions assume the same x64 Windows installation, PowerShell 7.6, Python 3.12, paths on C and G, WSL 2 and the same already-built release artifacts with matching SHA-256 values. The user-specific source roots are intentionally excluded.

1. Supply separate stock, old custom and Fast worktree roots. Put the matching `wisp.exe` and `wispd.exe` in each `target/release`. Provide the archive and manifest under `dist` for each older edition. Fast uses `dist/fast` with its archive, manifest, prepared disk and disk sidecar. Retain the matching Fast PowerShell module in its source tree.
2. Keep the matching Docker CLI, Buildx and Compose under Fast’s `dist/bin` and `dist/cli-plugins`. Place the pinned `alpine-minirootfs-3.25.0-x86_64.tar.gz` in the Fast worktree's `.cache/downloads`. Hashes are in [versions.json](versions.json) and [platform.json](platform.json).
3. Review [matrix.json](matrix.json). The first array names the fields. Each subsequent array lists one cohort in chronological order within that cohort. The omitted last field defaults to nftables. The 32 profiles include 16 for the main comparison, eight for workflows, two for Fast tasks, four for resources and clean restarts, and two for the selected CLI follow-up. Keep the nine follow-up cases fixed to replicate this report. They were selected after the original main comparison. Run just one profile at a time with other compilation stopped where possible. Keep at least 30 GiB free on each drive and at least 6 GiB physical and commit headroom. The harness checks these before starting.
4. `one.py` with no arguments lists the plan and does no WSL work. With a label it starts exactly that profile and refuses to overwrite an existing measurement directory. The supplied paths below are PowerShell variables for local directories. The examples run the first two profiles. Use `--fast` and `--results` for every label, adding `--stock` or `--shim` for the corresponding older build.

```powershell
python -B harness/one.py
python -B harness/one.py --label matrix-11-stock-r2 --stock $StockRoot --fast $FastRoot --results $PrivateOutput
python -B harness/one.py --label matrix-12-shim --shim $CustomRoot --fast $FastRoot --results $PrivateOutput
```

Each profile launches a dedicated PowerShell process. It verifies artifact identities, creates a random temporary home, confirms the exact registration under that home and uses a unique test pipe. It checks the actual guest and supervises the command assertions, stops the daemon, unregisters only its temporary distribution and removes that test home. Logs and raw Windows output in `$PrivateOutput` can contain local paths and identifiers. Keep those private. The public dataset is the normalized, allowlisted output from `ingest.py`.

After completing every planned label, use a fresh report directory. The following produces the normalized observations, summaries and page. Do not mix future timings with this report’s existing conclusions, hardware metadata or hashes.

```powershell
python -B harness/ingest.py --results $PrivateOutput --out $FreshReport
python -B harness/render.py --out $FreshReport
```

Use `--partial` on both steps to inspect work in progress after all four paths have completed at least one wave. A partial page carries a visible warning. The run log distinguishes unfinished or invalid trials. The new data are only valid for a full comparison once the validator can account for every label and measurement.
