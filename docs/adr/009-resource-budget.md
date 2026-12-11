# ADR-009: Resource budget and how we measure it

- Status: Accepted (2026-12-11)
- Issue: [#10](https://github.com/arellak/Wisp/issues/10)

## Context
Wisp exists because Docker Desktop uses too much RAM and CPU. Without measurable targets, this goal will erode. This ADR sets budgets that every milestone is checked against.

## Decision: target budgets (Windows 11, x64; to be validated in #42)
| State | Target |
|---|---|
| wispd idle, engine stopped | ≤ 15 MB private working set, ~0% CPU, 0 MB WSL VM memory attributable to Wisp |
| Engine running, 0 containers | ≤ 200 MB in the WSL VM attributable to the `wisp` distro |
| GUI window open | ≤ 60 MB; 0 MB when closed (the process exits) |
| `wisp` CLI | short-lived, ≤ 10 MB |
| Cold start (VM not running) → `docker ps` answers | ≤ 4 s |
| Warm start (VM up, distro stopped) → `docker ps` answers | ≤ 1.5 s |
| Idle shutdown after the last container stops | configurable, default 5 min (#37) |

## How we measure
- Host processes: private working set from the Windows API, sampled by `cargo xtask bench` (#42).
- Distro memory:
  - Measure in two ways: `/sys/fs/cgroup/<wisp>/memory.current` (#38), and the delta of the `vmmemWSL` working set with no other distros running.
- Results go into `docs/benchmarks.md`, compared with Docker Desktop on the same machine.

## Consequences
- A change that clearly regresses a budget needs a `type:problem` issue or an ADR update.
- Binary size and startup time are tracked alongside memory.

## Related
- Validated by [#42](https://github.com/arellak/Wisp/issues/42). Related: [#36](https://github.com/arellak/Wisp/issues/36), [#37](https://github.com/arellak/Wisp/issues/37), [#38](https://github.com/arellak/Wisp/issues/38), [#39](https://github.com/arellak/Wisp/issues/39).
