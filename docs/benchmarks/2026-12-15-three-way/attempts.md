# Exclusions and retries

[Comparison](README.md) · [Data collection](method.md) · [Profile ledger](data/profiles.csv)

The benchmark requires every assigned workload and assertion to pass on a fresh isolated guest. Pilots validate the harness before measurement. They never enter the published timings. An incomplete profile is rejected in its entirety, with a new label used for any replacement. No time-based outlier filter is applied.

| Attempt | What happened | Treatment |
|---|---|---|
| Initial harness checks | The first PowerShell invocation hit a harness parsing problem. The legacy daemon launch then exposed an unsupported background option. | Fixed the launch scripts before measurement. |
| Feature pilots | Small disposable runs checked the stock, custom, Fast CLI and Fast resident paths, raw Docker API, tasks, transfer verification, resource collection and wake behavior. | Excluded. |
| `matrix-11-stock` | The first legacy isolation wrapper created a new network namespace with loopback down. Docker could not bind a local test port when starting the HTTP fixture. | Excluded all of that attempt. Enabled loopback only inside the new private namespace, verified HTTP on both older versions, and restarted the first wave at `matrix-11-stock-r2`. |
| Supplemental pilots | Exploratory checks covered additional configurations and diagnostics. | Excluded from all results, including the 100-call CLI follow-up. |

The first attempt at `matrix-13-resident` was interrupted during the transfer block. The test-specific daemon, registration and temporary home were identified and removed. That profile was excluded in full and repeated from the beginning as `matrix-13-resident-r2`.

The [final plan](harness/matrix.json) keeps the 16 main profiles and 16 supplemental profiles. We shortened the supplemental work to limit elapsed time. We omitted dedicated comparisons of runtime, storage format, host executable location, firewall, automatic wake and post-build idle behavior. We added a focused follow-up on the nine slower Fast CLI p95s after reviewing the main data. It leaves the original scores unchanged.

All measurements used copies in dedicated test homes. The unsuccessful HTTP setup is a fixture issue, separate from normal product behavior. A deliberate stale task handle is expected to fail after restart and is checked outside the timed samples.
