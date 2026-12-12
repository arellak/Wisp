# ADR-012: Resource limits and memory reclaim for the engine

- Status: Accepted for the WSL2 backend (2026-12-11); the cgroup and reclaim parts apply inside any Linux guest. The VM backend is reopened by #75 (ADR-013).
- Date: 2026-12-11
- Issue: #33. Implemented by #38 (caps) and #39 (reclaim). Related: #10 (ADR-009 budget), #23 (wisp-agent), #34 (`.wslconfig`).
- Evidence: [docs/research/memory.md](../research/memory.md). In this ADR, [M] means measured, [S] means taken from the WSL source or docs, and [I] means inferred.

## Context

- All WSL2 distros share one utility VM. `.wslconfig` (`memory`, `processors`, `autoMemoryReclaim`) is global and changes the user's other distros, so per #34 Wisp may only change it opt-in.
- Wisp needs two things:
  - a cap on what Docker can take;
  - a way to give memory back to Windows after builds and pulls.
- It needs both without changing anything VM-wide.

Findings on WSL 3.0.5, kernel 6.18:

**cgroups**

- [M] cgroup v2 is the only hierarchy. Each distro has its own cgroup namespace rooted at `/wsl-user/distro-<N>`. Root inside the distro can enable controllers, create sub-cgroups and write limits there. No kernel command-line change is needed.
- [M] WSL already caps all distros together: `/wsl-user` `memory.max` is the VM's RAM minus 32 MiB, and `cpu.max` is the CPU count minus 1 ms per 100 ms period.

**Limits**

- [M] dockerd's `cgroup-parent` (cgroupfs driver) puts containers under our cgroup.
- [M] `memory.max` and `cpu.max` there cap containers, builds, pulls and the engine together:
  - A container that goes over is OOM-killed, and the engine survives.
  - Page cache counts against the cap but is reclaimed and never OOM-kills.
- [M] `memory.high` on a cgroup that also holds dockerd and containerd, with no swap, made the engine unresponsive for minutes.
- [M] dockerd 29 and containerd run with `oom_score_adj=0`.

**Returning memory to Windows**

- [M][S] Freed guest pages go back to Windows within 2–6 s through free page reporting (128 KiB blocks).
- [M] What keeps `vmmemWSL` big is page cache. `memory.reclaim` with `swappiness=0` on our cgroup frees it in under 1 s and touches only our pages.
- [M][S] WSL's default `autoMemoryReclaim=dropCache` fires only when the whole VM has been below 0.5 % CPU for 2 minutes:
  - Wisp alone: it fired 125 s after a build.
  - A container using 10 % of one core blocked it.
  - Busy distros of other users block it too.

**Budget and stability**

- [M] Engine idle with 0 containers uses 182 MB in its cgroup before reclaim and about 130 MB after. The `vmmemWSL` delta is about 110–135 MB. That is within the ADR-009 limit of ≤ 200 MB.
- [M] #157, Docker 29.10.2: a freshly started engine sat at 237 MiB until reclaimed: 26 MiB anon, 92 MiB mapped binaries and 114 MiB of unmapped cache, most likely readahead of the same binaries [I]. A start-up `light` reclaim brings it to 128–164 MiB ([benchmarks](../benchmarks.md)).
- [M] When Windows ran low on commit, the VM kernel panicked with a machine check and every distro died. So a VM that grows to its full default size (50 % of host RAM) is a stability risk, not only a RAM cost.

## Decision

### 1. One cgroup subtree per engine

`wisp-agent` creates this layout at each distro start, using namespace-relative paths:

```
/sys/fs/cgroup/wisp              limits: memory.max, memory.swap.max, cpu.max   (no processes)
/sys/fs/cgroup/wisp/engine       wisp-agent, containerd, dockerd, shims         (memory.low 64 MiB [I])
/sys/fs/cgroup/wisp/containers   cgroup-parent for all containers              (optional memory.high)
```

Steps:

1. `echo "+cpu +memory +pids +io" > cgroup.subtree_control` at `/sys/fs/cgroup`, `/wisp` and `/wisp/containers`.
2. Write the agent's PID to `/wisp/engine/cgroup.procs` before it starts containerd.
3. Set `daemon.json` to `{"cgroup-parent": "/wisp/containers", "exec-opts": ["native.cgroupdriver=cgroupfs"]}`. [M] for `/wisp`; [I] for the extra level, which #38 verifies.
4. Start the engine with an explicit, clean environment. [M] A `XDG_RUNTIME_DIR` inherited from WSLg broke builds.
5. Set `oom_score_adj` to `-999` for wisp-agent and containerd, and `-500` for dockerd.
6. On engine stop, remove the container cgroups and the `wisp` subtree. A stale subtree can stop WSL from removing the distro's cgroup [I].
7. Production code never enters PID 1's namespaces (no `nsenter -t 1`), and never reads or writes outside `/sys/fs/cgroup` of its own namespace.

### Scope of writes on WSL

The distro's cgroup namespace root and the utility VM's root are different. Setup enables missing controllers at the distro root, and teardown restores those controllers and the agent's original membership. Live resource limits and light reclaim write only below `/sys/fs/cgroup/wisp`. Neither operation needs access to a sibling distro.

The following operations affect the shared VM and are outside the WSL resource policy ([#78](https://github.com/arellak/Wisp/issues/78)).

- Writing `/proc/sys/vm/drop_caches` discards caches across distros. Wisp never uses it.
- Writing `/proc/sys/vm/compact_memory` compacts memory across distros. The WSL agent rejects full reclaim before this write.
- Changes to the VM root cgroup, global VM sysctls or the user's `.wslconfig` can affect other distros. Wisp does not use them to apply engine limits.
- A WSL shutdown stops all distros. Resource changes do not require one.

The engine's bridge and firewall settings have separate effects in the shared network namespace. See [firewall backend](../config.md#firewall-backend).

### 2. Limits (#38)

`ApplyLimits` writes these values live; the engine is not restarted.

| Config | Default | Write |
|---|---|---|
| `resources.memory_max` | 50 % of VM `MemTotal`, at least 2 GiB. `unlimited` allowed. | `/wisp/memory.max` |
| `resources.swap_max` | `0` | `/wisp/memory.swap.max` |
| `resources.memory_high` | unset | Only `/wisp/containers/memory.high`, and only accepted when `swap_max > 0`. Never on `/wisp` or `/wisp/engine`. |
| `resources.cpus` | unset (`max`) | `/wisp/cpu.max` = `"<cpus×100000> 100000"` |

OOM events come from the `oom_kill` counter in `/wisp/memory.events`. The agent reports them to wispd for the tray and GUI. `wisp status` reports `/wisp/memory.current`.

### 3. Reclaim (#39)

The agent's `Reclaim { mode }` has two modes:

- **`light`**: write `"<file − file_mapped − 32 MiB> swappiness=0"` to `/wisp/memory.reclaim`, and only if that amount is over 32 MiB. Treat `EAGAIN` as success. Amended by #157: the first version kept 64 MiB and skipped less than 128 MiB, so it never freed the about 114 MiB of unmapped cache an engine start reads in [M].
- **`full`**: `light`, then `echo 1 > /proc/sys/vm/compact_memory`. Amended by #39: compaction is VM-wide, and on WSL the VM runs the user's other distros, so an agent on the stdio carrier (WSL) refuses `full` with `unsupported` and wispd never asks for it. `full` stays for an own VM (ADR-013), where the VM is Wisp's alone.

`drop_caches` is not used: it is VM-wide and evicts other distros' cache, and in our tests it worked no better.

Policy in wispd (`resources.reclaim = off|gentle|aggressive`, default `gentle`):

- **`gentle`**: run `light` 60 s after the last pull, build, load or prune with no API activity, and once 60 s after the engine is ready with no API activity (#157).
- **`aggressive`**: as `gentle`, plus `light` every 5 min while reclaimable file cache is over 256 MiB, plus `full` when idle shutdown is skipped because containers still run (own VM only, see above).
- **Never during heavy I/O**: no reclaim while a pull, build (including BuildKit sessions), image load, save, push, commit, export, archive copy or prune is in flight. Each needs at least 64 MiB of reclaimable cache (`light` keeps 32 MiB and skips less than 32 MiB). [#39, #157]
- **Rate limits**: at most one `light` per 60 s and one `full` per 10 min.
- **Logging**: each run logs `memory.current` before and after, and the `vmmemWSL` working set 10 s later.

WSL's own `autoMemoryReclaim` stays as it is and acts as a backstop.

### 4. Reporting

- Wisp's usage is `/wisp/memory.current`, reported by the agent.
- The VM total is the `vmmemWSL` working set on Windows, read with `Get-Process`. When other distros are running, the UI says so (`wsl -l --running`). `PrivateMemorySize64` is not used [M].

### 5. VM-level settings

- No `kernelCommandLine` is needed.
- Any `.wslconfig` key (`memory`, `autoMemoryReclaim`, `vmIdleTimeout`) is only an opt-in suggestion, under the rules of #34.

## Alternatives considered

- **`.wslconfig` `memory=` / `processors=` as the main cap.** Rejected:
  - it is global and changes other distros;
  - it needs `wsl --shutdown` to take effect;
  - see #34.
- **`kernelCommandLine = cgroup_no_v1=all`.** Not needed, because v1 is already unused [M]. It is also a global change.
- **Per-container limits only (`docker run --memory`).** Rejected:
  - it does not cap the engine, build cache or page cache;
  - users would have to set it on every container.
- **`memory.high` on the whole engine as the soft limit.** Rejected [M]: it stalled the engine.
- **Global `drop_caches` + `compact_memory` as the main reclaim (#39's first draft of `full`).** Rejected:
  - it evicts other distros' caches;
  - cgroup-scoped `memory.reclaim` returns memory just as fast [M].
  - Compaction stays in `full` because it is harmless and helps on fragmented VMs; #39 limits it to an own VM, because on WSL it would act on the user's other distros too.
- **Rely on WSL's `autoMemoryReclaim` (default `dropCache`, or opt-in `gradual`).** Rejected as the main mechanism: any CPU activity in the VM blocks its VM-wide idle gate [M][S].
- **`systemd` delegation.** Rejected: there is no systemd in the `wisp` distro (ADR-010), and the cgroupfs layout above is enough.
- **Reading other distros' cgroups through the root cgroup namespace (`nsenter -t 1 -C`).** Rejected:
  - it depends on WSL internals;
  - it is not needed for Wisp's own numbers;
  - it was being looked into as a possible factor in a WSL service failure during the spike, but was not confirmed.

## Consequences

- Positive:
  - Caps and reclaim affect only Wisp, apply live, and need no `.wslconfig` edit or `wsl --shutdown`.
  - Engine idle memory (about 130–182 MB) fits ADR-009, with about 20 MB of headroom for the agent before reclaim and about 65 MB after.
  - After a build, `vmmemWSL` comes back to its earlier level within seconds of a `light` reclaim, even with containers running. This is what #39's acceptance criteria need.
  - The default `memory_max` keeps Wisp from pushing the VM to its full size. On this machine that was what crashed the VM under host commit pressure.
- Negative:
  - A default cap of 50 % of VM RAM can OOM-kill workloads that would run under Docker Desktop. The cap must be easy to raise, and OOM events must be visible.
  - With `swap_max=0`, a container gets OOM-killed where it could have swapped.
  - After a reclaim, the first API call can be slower (up to about 1.3 s) when mapped engine pages were evicted. The `file_mapped` floor in `light` reduces this.
  - The cgroup path is namespace-relative. Wisp cannot, and does not try to, see or report other distros' usage beyond the `vmmemWSL` total.
- Follow-ups:
  - #38: verify `/wisp/containers` as `cgroup-parent` and `memory.low` on the engine.
  - #42: measure wisp-agent RSS, distro termination with other distros running, and `vmIdleTimeout`.
  - BuildKit and buildx: check where build-step cgroups land.
