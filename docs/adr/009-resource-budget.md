# ADR-009: Resource budget and how we measure it

- Status: Accepted (2026-12-11); start targets amended 2026-12-12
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
| Cold start (VM not running) → `docker ps` answers | ≤ 6 s (was ≤ 4 s, see [Amendment](#amendment-2026-12-12-start-targets)) |
| Warm start (VM up, distro stopped) → `docker ps` answers | ≤ 3 s (was ≤ 1.5 s); ≤ 2 s with the opt-in nftables firewall backend |
| Idle shutdown after the last container stops | configurable, default 5 min (#37) |

## How we measure
- Host processes: private working set from the Windows API, sampled by `cargo xtask bench` (#42).
- Distro memory:
  - Measure in two ways: `/sys/fs/cgroup/<wisp>/memory.current` (#38), and the delta of the `vmmemWSL` working set with no other distros running.
- Results go into `docs/benchmarks.md`, compared with Docker Desktop on the same machine.

## Amendment (2026-12-12): start targets
The first targets of 4 s cold and 1.5 s warm were set before anything was measured. After the work of [#158](https://github.com/arellak/Wisp/issues/158) and [#168](https://github.com/arellak/Wisp/issues/168) the measured medians on the benchmark machine ([benchmarks](../benchmarks.md)) are:

- Warm start, benchmark: 2.80 s (2.94 s before #158). On an empty engine: 2.22 s with iptables, about 1.55 s with nftables.
- Cold start, empty engine after a natural WSL exit: 5.33 s (5.55 s before #158).

Most of what remains is outside Wisp: WSL booting the VM and starting the distro (about 3 s of a cold start), and dockerd's firewall setup with iptables (about 0.7 s, 0.25 s with nftables). The default stays iptables, Docker's own default: with nftables, Swarm and rules in the `DOCKER-USER` chain do not work as before ([#191](https://github.com/arellak/Wisp/issues/191), [FAQ](../guide/faq.md#firewall-backend)).

The targets are therefore the measured medians plus a small margin: cold ≤ 6 s, warm ≤ 3 s, and warm ≤ 2 s with nftables. A change that pushes a median past them is a regression under the rule below. Faster starts stay welcome but are no longer tracked as a budget miss.

## Consequences
- A change that clearly regresses a budget needs a `type:problem` issue or an ADR update.
- Binary size and startup time are tracked alongside memory.

## Related
- Validated by [#42](https://github.com/arellak/Wisp/issues/42). Related: [#36](https://github.com/arellak/Wisp/issues/36), [#37](https://github.com/arellak/Wisp/issues/37), [#38](https://github.com/arellak/Wisp/issues/38), [#39](https://github.com/arellak/Wisp/issues/39).
