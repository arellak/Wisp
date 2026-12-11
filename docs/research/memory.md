# Research: memory and CPU limits for the engine inside the shared WSL2 VM

Issue: #33. Feeds: #38 (caps), #39 (reclaim), #10 / ADR-009 (budget), #34 (`.wslconfig`). Decision: [ADR-012](../adr/012-resource-limits-and-reclaim.md).

Date: 2026-12-11. Status: done, with the gaps listed in [Open points](#open-points).

Every number below is tagged:

- **[M]** measured in this spike on the test machine.
- **[S]** read from the WSL 3.0.5 source code (`microsoft/WSL`, tag `3.0.5`) or the Microsoft docs.
- **[I]** inferred, not measured directly.

## TL;DR

1. **[M]** cgroup v2 is the only hierarchy. Each distro gets its own cgroup namespace and can write to its own subtree. **No `kernelCommandLine` change is needed.**
2. **[M]** We put containerd and dockerd in `/sys/fs/cgroup/wisp/engine` and set `"cgroup-parent": "/wisp"`. Containers then land in `/sys/fs/cgroup/wisp/<id>`. `memory.max` caps the whole engine. At the limit the kernel OOM-kills the biggest container process, the engine survives, and Docker reports `OOMKilled=true`. Page cache counts against the limit but is reclaimed, so it never causes an OOM kill. `cpu.max` caps CPU accurately.
3. **[M]** **Do not put `memory.high` on the cgroup that holds dockerd/containerd.** With `memory.high` set and no swap, the engine stopped responding: `docker ps` took over 10 s and timed out, and the allocating container stalled for about 3 minutes.
4. **[M]** Freed guest memory returns to Windows in **2–6 s**, through free page reporting (128 KiB blocks). Two calls work equally well. `memory.reclaim` with `swappiness=0` on `/wisp` freed 1.7 GB in 0.5 s. `drop_caches=1` freed 1.6 GB in 0.4 s. In both cases `vmmemWSL` fell by about 1.5 GB within 6 s.
5. **[M][S]** WSL 3.0.5's default `autoMemoryReclaim=dropCache` only fires when the **whole VM** has been below **0.5 % CPU for 2 minutes**. It fired about 125 s after a build ended when Wisp was the only workload. A container using 10 % of one core (0.97 % of the VM) blocked it completely. Other distros block it too. Wisp needs its own reclaim.
6. **[M]** Engine idle with 0 containers: **`/wisp` `memory.current` = 182 MB** (two runs: 182.7 and 182.2 MB). Of that, about 150 MB is file cache and 28 MB is anon. The `vmmemWSL` delta was about **+110–135 MB**. After a reclaim, steady state is **125–137 MB**. That meets the ADR-009 limit of 200 MB, with about 20–60 MB of headroom for `wisp-agent`.
7. **[M]** Host memory exhaustion crashes the whole VM. During this spike the VM kernel panicked with a machine check after Windows reported low virtual memory, and `vmmemWSL` was at 9.75 GB. That takes down every distro, not only Wisp. Capping `/wisp` is therefore also a stability measure.

## Environment

| Item | Value |
|---|---|
| Host | Windows 11 Pro 10.0.26300, 32 GB RAM, 12 logical CPUs, pagefile 8 GB (commit limit 40.9 GB) |
| WSL | 3.0.5.0, kernel 6.18.58.1-microsoft-standard-WSL2, WSLg 1.0.79, no `~/.wslconfig` |
| VM defaults (observed) **[M]** | MemTotal 15 958 MB (50 % of host), swap 4 096 MB (`/dev/sdc`), `nr_cpus=12`, `swappiness=60` |
| Test distro | `wisp-test-memory`, Alpine minirootfs 3.25.0 (sha256 `2ca566ad…b568`, verified against `.sha256` file) |
| Engine | Docker static 29.10.2 (sha256 `6813af07…01d9`), containerd 2.4.3, runc 1.5.3, `iptables` 1.8.13 (nft) |
| Raw data | `.cache/research-memory/data/` (`vmmem.csv`, `events.csv`, `wstat.log`, `limits.log`), not committed |

**Measurement caveat [M]:** other agents ran their own `wisp-*` distros in the same VM for most of the session (`wisp-test-transport`, later `wisp-build-*`). For example, `wisp-test-transport` filled 3 GB of page cache between 08:05 and 08:09. So `vmmemWSL` numbers taken in the first VM (before 08:24) include other workloads. To attribute memory to Wisp I used the guest-side cgroup counters. After the VM restart at 08:24, from about 08:28 on, `wisp-test-memory` was the only running distro, so the `vmmemWSL` deltas from the second VM ("V2") are clean.

## Method

- **Windows side:** a PowerShell loop sampled `Get-Process vmmemWSL` (`WorkingSet64`, `PrivateMemorySize64`) and host free RAM every 2 s into `vmmem.csv`. Timestamped markers went into `events.csv`.
- **Guest side:**
  - A 2 s sampler logged VM-wide `/proc/meminfo` and per-distro `memory.current`. To see the other distros' cgroups it entered the VM's root cgroup namespace (see [Init namespace access](#init-namespace-access-what-was-done)).
  - `wstat.sh` printed `memory.current`, `memory.peak` and the `memory.stat` breakdown for `/`, `/wisp`, `/wisp/engine`, plus the RSS and PSS of the engine processes.
- **Engine start** emulated what `wisp-agent` will do (`engine.sh`):
  ```sh
  echo "+cpu +memory +pids +io" > /sys/fs/cgroup/cgroup.subtree_control
  mkdir -p /sys/fs/cgroup/wisp/engine
  echo "+cpu +memory +pids +io" > /sys/fs/cgroup/wisp/cgroup.subtree_control
  echo $$ > /sys/fs/cgroup/wisp/engine/cgroup.procs
  # /etc/docker/daemon.json: {"cgroup-parent": "/wisp", "exec-opts": ["native.cgroupdriver=cgroupfs"]}
  containerd & ; exec dockerd --containerd=/run/containerd/containerd.sock
  ```
- **Workloads:**
  - `docker pull python:3.13`: 1.64 GB on disk, 437 MB content.
  - `docker build` of `RUN dd if=/dev/urandom of=/big1 bs=1M count=768`.
  - A Python allocator that touches every page (`alloc.py`).
  - `stress-ng --cpu`.
  - `dd` writing and reading back a 3 GB file.

## Q1: Is cgroup v2 available and writable? Do we need `cgroup_no_v1=all`?

### Measured [M]

**Mounts and controllers**

- Only `cgroup2 on /sys/fs/cgroup (rw,nosuid,nodev,noexec,relatime,nsdelegate)` is mounted.
- `/proc/cgroups` lists every v1 controller with `hierarchy 0`, so none is bound to a v1 hierarchy.
- `cgroup.controllers` = `cpuset cpu io memory hugetlb pids rdma`.
- `cgroup.subtree_control` is empty at first.

**WSL's cgroup layout.** The distro runs in its **own cgroup namespace**. Seen from the VM root:
  ```
  /                         (WSL system: mini_init, plan9, GNS)       subtree: all controllers
  /wsl-user                 memory.max = totalram - 32 MiB, cpu.max = 11.99 CPUs (WSL 3.x)
  /wsl-user/internal
  /wsl-user/distro-<N>      <- this is "/" inside the distro (cgroup ns root), N changes every start
  /wsl-user/distro-<N>/non-systemd   <- all distro processes start here
  ```
  - dmesg at boot: `WSL user cgroup created with memory.max=16700416000 (totalram=16733970432, reserved=33554432)` and `cpu.max=1199000 100000`.
  - Each distro root starts with `memory.max = max` and `cpu.max = max`.
  - WSLg's system distro and every user distro are siblings under `wsl-user`.

**Writable from inside the distro, as root.**
  - `echo "+cpu +memory +pids +io" > /sys/fs/cgroup/cgroup.subtree_control` succeeded.
  - `mkdir /sys/fs/cgroup/wisp` and moving processes into it worked.
  - Writing `memory.max`, `memory.high`, `memory.swap.max`, `cpu.max` and `memory.reclaim` on `/wisp` all worked, and changes applied live.

### From the docs and source [S]

- `wsl.conf [automount] cgroups` defaults to `v2`.
- `.wslconfig [wsl2] isolateDistroCgroup` defaults to `true`. That setting creates the per-distro cgroup namespace above.

### Answer

- cgroup v2 is available and writable. **No `kernelCommandLine` is needed.**
- `cgroup_no_v1=all` would change nothing on this kernel, because no v1 hierarchy is mounted. Since it is a VM-wide `.wslconfig` change, it would also fall under the opt-in rules of #34. Do not use it.
- Caveat: the distro cgroup path (`distro-<N>`) is not stable. Always use paths relative to the namespace (`/sys/fs/cgroup/wisp`).

## Q2: Do `memory.max`, `memory.high` and `cpu.max` on `/wisp` cap the whole engine?

### Placement [M]

- `docker info` reports `Cgroup Driver: cgroupfs` and `Cgroup Version: 2`.
- Containers were created at `/sys/fs/cgroup/wisp/<container-id>`, with a private cgroupns: `/proc/self/cgroup` inside the container shows `0::/`.
- containerd, dockerd and `containerd-shim-runc-v2` stayed in `/wisp/engine`.
- Build steps (legacy builder; the static bundle has no buildx) and pull/unpack I/O were charged to `/wisp`: after a pull, `/wisp` held 1 703 MB of file cache.

### Limit tests [M]

All of these were set live on `/wisp`, with no engine restart.

| Test | Setting | Workload | Result |
|---|---|---|---|
| L1 OOM | `memory.max=1G`, `memory.swap.max=0` | container touches 2 GB anon | Killed at about 900 MB after 1.3 s, exit 137, `docker inspect` `OOMKilled=true`. dmesg: `constraint=CONSTRAINT_MEMCG, oom_memcg=/wsl-user/distro-857/wisp, task=python3`. `/wisp` `memory.events`: `max 4810 oom 7 oom_kill 1`. **dockerd and containerd survived** (same PIDs) and `/wisp/engine` `memory.events` stayed all zero. The OOM was triggered by an allocation in **containerd** (`containerd invoked oom-killer`), but the victim was the largest task. |
| L2 page cache | `memory.max=1G`, swap 0 | container writes 3 GB with `dd`, then reads it back | No OOM. Finished in 9 s (589 MB/s write). `memory.current` peaked at **1023 MB**: page cache **counts** and is **reclaimed at the limit** (`pgsteal` 2.07 M pages). |
| L3a baseline | no limits | 800 MB anon | 1.4 s |
| L3b high, no swap | `memory.high=512M`, `swap.max=0` | 800 MB anon | **The allocator stalled in D state for about 3.5 minutes** (`high` events +25 279; memory PSI `full avg10` 75 %). **`docker ps` timed out after 10 s, so the engine was unusable.** After I set `memory.high=max` it took about 30 s to recover. |
| L3c high + swap | `memory.high=512M`, swap allowed | 800 MB anon | Done in 15 s, with the excess in swap (`high` events +1 937). `docker ps` took 3.2 s during the run. |
| L4 cpu | `cpu.max=max` vs `200000 100000` | `stress-ng --cpu 8` for 15 s | 121 CPU-s (6.6 CPUs on average) vs **30.9 CPU-s (1.67 CPUs on average)**, `nr_throttled` +151 |

Other observations [M]:

- **OOM priority.** dockerd 29.10.2 and containerd run with `oom_score_adj=0`; Docker no longer lowers this by default. They are protected today only because containers are usually bigger. The agent must set the value itself.
- **Proactive reclaim swaps out the engine.** Without `swappiness=0`, `memory.reclaim` on `/wisp` pushed the engine's anon memory (29 MB) to swap. The next `docker info` took 1.33 s because pages had to fault back in.
- **Inherited environment.** dockerd inherited `XDG_RUNTIME_DIR=/mnt/wslg/runtime-dir` from the WSL session. After that directory disappeared (WSLg was broken after the VM crash), builds failed with `failed to create temp dir: stat /mnt/wslg/runtime-dir`. The agent must start the engine with a clean, explicit environment.

### Answer

- `memory.max` and `cpu.max` on `/wisp` reliably cap the whole engine: containers, builds, pulls and the engine itself.
- At the limit the biggest container is OOM-killed, not the engine, and the engine stays healthy. This holds if the agent also lowers `oom_score_adj` for the engine processes.
- Page cache counts against the limit but only ever gets reclaimed. It never causes an OOM kill.
- `memory.high` **must not** cover the engine processes. If it is offered at all, apply it to a containers-only sub-cgroup, and only when swap is allowed.

## Q3: How does freed memory get back to Windows?

**Mechanism [M][S]**

- The kernel command line contains `page_reporting.page_reporting_order=5`, and dmesg shows `hv_balloon: Cold memory discard hint enabled with order 5`.
- Free page reporting hands free 128 KiB (order-5) blocks back to Hyper-V.
- There is no balloon-style shrinking of the VM's memory size: `MemTotal` stays at 15.9 GB.
- `vmmemWSL` `WorkingSet64` follows guest free memory within seconds.
- `PrivateMemorySize64` is not reliable. In the first VM it stayed at 2.44 GB after `WorkingSet64` had dropped to 1.1 GB. Use the working set.

**WSL's own reclaim [S]** (`src/linux/init/util.cpp`, `RunMemoryReduction`, identical at tag 3.0.5)

- `autoMemoryReclaim` defaults to `dropCache` (documented on Microsoft Learn).
- A worker at `SCHED_IDLE` priority polls every 10 s.
- It acts only when VM-wide busy CPU (all CPUs; user + system + irq + …) has been **≤ 0.5 % over a 2-minute window** and the last 10 s were also idle.
- Then it writes `3` to `/proc/sys/vm/drop_caches`, once per idle period, and `1` to `/proc/sys/vm/compact_memory`.
- `gradual` mode instead calls `memory.reclaim` on the VM root cgroup in steps of `totalram/32` (between 256 MiB and 1 GiB), keeping 128 MiB of cache.

### Measured timelines [M]

`vmmemWSL` working set, sampled every 2 s:

| Case | Before | After | Time to the new level | Notes |
|---|---|---|---|---|
| WSL auto `dropCache`, Wisp only (V2), after a 768 MB build | 2 559 MB | 1 407 MB at +2 s, 952 MB at +8 s, 920 MB at +15 s | ~10 s | Fired at 08:37:00, **125 s after the build ended**. `drop_pagecache` 1→2 and compaction ran. |
| WSL auto `dropCache`, Wisp only (V2), idle engine | 1 167 MB | 872 MB | < 10 s | Fired at 08:30:22, about 2 min after engine start. `/wisp` went from 182 to 125 MB. |
| WSL auto `dropCache`, first VM | 2 392 MB | 1 132 MB | 2 s | `drop_pagecache` 0→1 at about 08:00:12 |
| WSL auto, **other distros busy** | 3.9–6.2 GB | no change | **never fired in 9 min** | `/wisp` kept 1.7 GB of cache from the pull |
| WSL auto, **container at 10 % of one core** (VM busy 0.97 %) | 2 560–2 630 MB | no change | **never fired in 3 min** | This is the #39 scenario |
| `memory.reclaim "4G swappiness=0"` on `/wisp`, first VM after pull | 6 067 MB | 5 013 MB at +4 s, 4 871 MB at +20 s | ~20 s | `/wisp` 1 882→55 MB in **0.63 s**. Guest MemFree +1.55 GB; about 77 % was returned without compaction (the VM was fragmented by other distros). |
| then `compact_memory` | 4 838 MB | 4 393 MB | ~10 s | 2.8 s of sys CPU; returned another 445 MB, possibly including other distros' fragments |
| `sync; drop_caches=1` (V2, busy container) | 2 571 MB | 1 614 MB at +2 s, 1 060 MB at +4 s, 984 MB at +9 s | ~9 s | `/wisp` 1 775→164 MB, 0.41 s |
| `memory.reclaim "<file bytes> swappiness=0"` on `/wisp` (V2, busy container) | 2 563 MB | 1 582 MB at +2 s, 1 094 MB at +4 s, 1 035 MB at +6 s | ~6 s | `/wisp` 1 781→71 MB, 0.48 s, EAGAIN (asked for more than was reclaimable; expected) |

### Answer

- Free page reporting is always on and fast: seconds, not minutes.
- What keeps `vmmemWSL` large is page cache that is never freed. WSL's `dropCache` frees it only when the whole VM is idle.
- Cgroup-scoped `memory.reclaim` with `swappiness=0` is as fast and effective as `drop_caches` on a VM that only runs Wisp. It touches only Wisp's pages, and it does not swap the engine.
- `drop_caches` and `compact_memory` are VM-wide, so they also evict other distros' cache.
- `autoMemoryReclaim` modes:
  - `gradual` and `disabled` were not tested, since they need a `.wslconfig` change.
  - From the source **[S]**, `gradual` uses the same idle gate, so it is no better for the "container still running" case.

## Q4: Distro termination and VM shutdown

**[M]**

- With no process holding it, the test distro was stopped and restarted automatically: its cgroup changed from `distro-181` to `distro-650`, roughly 15 s after the last `wsl` command exited.
- This matches `[general] instanceIdleTimeout = 15000` ms **[S]**. The agent's long-lived process keeps the `wisp` distro alive. When it exits, WSL stops the distro after about 15 s.
- When the VM stopped (the coordinator ran an owner-approved `wsl --shutdown` at 08:44:44), the `vmmemWSL` process disappeared within one 2 s sample. **All memory goes back to Windows when the VM stops.**
- Fresh VM, one idle Alpine distro, no engine: `vmmemWSL` was about 1.07–1.09 GB.
  - That is VM overhead before WSL's first idle `dropCache`: kernel, `struct page` arrays for 16 GB, WSLg, and page cache from boot.
  - With the idle engine running and after WSL's drop, the whole VM settled at 872–929 MB (average 897 MB).

**Not measured:**

- Terminating `wisp-test-memory` while another distro keeps the VM running. The VM crash and then the coordinator's shutdown came first.
- The time from "last distro stopped" to "VM gone".

**[S]/[I]:**

- `vmIdleTimeout` defaults to 60 000 ms, so the VM should stop about 60 s after the last distro stops.
- When a distro terminates, its processes exit and its ext4 VHD is unmounted. The panic log shows `EXT4-fs (sdf): unmounting filesystem` when another agent's distro stopped. Unmounting drops that filesystem's page cache, and free page reporting then returns the memory within seconds. So Wisp's memory should come back even while other distros keep the VM alive **[I]**.
- The VM overhead (~0.9–1.1 GB) stays as long as any distro runs. Wisp can only reach "0 MB" by stopping its distro and letting the VM shut down, or by being the last distro to stop.

## Q5: Can Windows read VM total and used memory, and "Wisp's share"?

**[M]**

- **Total VM footprint:** `Get-Process vmmemWSL` → `WorkingSet64`, or the perf counter `\Process(vmmemWSL)\Working Set - Private`, which gave the same value. Both are readable as a normal user and cheap. Note:
  - There is one `vmmemWSL` for all distros.
  - It does not exist while the VM is stopped.
  - Its PID changes when the VM restarts.
- **Other sources:** `hcsdiag.exe` is present but was not tested (it needs admin). Hyper-V counter sets, such as `Hyper-V VM Vid Partition`, exist but were not evaluated.
- **Inside the guest, without special privileges:**
  - `/proc/meminfo` is VM-wide, not namespaced. `MemTotal - MemFree` is the guest's used memory, cache included.
  - `/sys/fs/cgroup/wisp/memory.current` is Wisp's own usage.
  - `/sys/fs/cgroup/memory.current` covers the whole `wisp` distro.

**[I] Recommended "Wisp's share":**

- Show `/wisp` `memory.current`, reported by the agent, as Wisp's usage.
- Show `vmmemWSL` `WorkingSet64` as the VM total. Add a note when other distros are running (`wsl -l --running`).
- The agent does not need to see other distros' cgroups. Do **not** enter the init/root cgroup namespace for this (see below).

## ADR-009 check: engine idle memory

Engine idle with 0 containers:

| Metric | First VM (08:03) | V2, Wisp only (08:29) |
|---|---|---|
| `/wisp` `memory.current`, 75–90 s after start **[M]** | 182.7 MB (anon 28.5, file 149.8, kernel 1.8, `file_mapped` 93.3) | 182.2 MB (anon 28.6, file 150.1, kernel 2.0, `file_mapped` 93.1) |
| dockerd / containerd RSS **[M]** | 82.1 / 39.7 MB | 81.4 / 40.4 MB |
| `/wisp` after WSL `dropCache` or `memory.reclaim swappiness=0` **[M]** | 8.5 MB just after the reclaim (all file pages gone) | 125–137 MB steady (mapped binaries fault back in) |
| `vmmemWSL` delta from engine start **[M]** | +188 MB (confounded by other distros) | **≈ +110–135 MB** (1 066–1 091 MB → ~1 200 MB average) |
| Whole VM after WSL drop, engine idle **[M]** | n/a | 872–929 MB |

**Verdict:**

- Engine idle measures **182 MB before reclaim and about 130 MB in steady state**. That is ≤ 200 MB, so ADR-009 passes for containerd + dockerd.
- `wisp-agent` is not included. The budget leaves it about 20 MB before reclaim (about 65 MB in steady state). The agent should target ≤ 15 MB RSS **[I]**.
- About 93 MB of the 182 MB is mapped executable pages of the dockerd and containerd binaries. Reclaim can drop them, but they come back on the next API call.
- Engine cold start in this setup **[M]**: containerd socket ready after about 3 s, dockerd `API listen` about 5 s later (first start, empty state). That is relevant to the ADR-009 cold-start budget and should be followed up in #42.

## Incident: VM kernel panic from host memory exhaustion

**[M]**

- At 08:23:56 the VM kernel panicked: `mce: [Hardware Error]: CPU 1: Machine Check Exception … Processor Context Corrupt` → `Kernel panic - not syncing: Fatal local machine check`. Dump: `%TEMP%\wsl-crashes\kernel-panic-1796973836-….txt`.
- At 08:23:57, Windows logged `Resource-Exhaustion-Detector` event 2004, "low virtual memory condition": `vmmemWSL` 9.75 GB, plus other host apps.
- Host commit limit: 40.9 GB.
- The load at the time:
  - my 3 GB-layer build;
  - another agent's distro, also running Docker;
  - host programs.
- All distros died, and WSL restarted the VM at 08:23:59.

**[I]**

- Hyper-V could not commit backing memory for guest RAM and injected a machine check into the guest.
- Lessons for Wisp:
  - The default VM size (50 % of host RAM) is not a guarantee. Windows commit pressure can take down the whole VM.
  - A `memory.max` on `/wisp` keeps Wisp from being the cause.
  - Reclaiming page cache early lowers the VM's committed working set.

**Aftermath [M]:**

- In the restarted VM, drvfs automount failed: `UtilConnectVsock: connect port 50002 failed 110` in `MountPlan9Share`, so `/mnt/c` and `/mnt/g` were missing.
- The WSLg runtime directory was gone.
- One `wsl -d` call returned `WSL_E_DISTRO_NOT_FOUND`.
- Later, starting new distros failed with `Wsl/Service/CreateInstance/E_UNEXPECTED`, reported by the coordinator. The owner approved a `wsl --shutdown`.

## Init namespace access: what was done

To see sibling distros' cgroups, I entered the VM's root cgroup namespace from inside my distro. PID 1 in the distro's PID namespace is the distro's WSL `init`, and that process lives in the VM's initial cgroup namespace.

Exact commands, all as root inside `wisp-test-memory`:

1. `nsenter -t 1 -C -m sh -c "…mount -t cgroup2…"` with BusyBox nsenter: **failed** (`unrecognized option: C`), so nothing ran.
2. After installing util-linux, I ran `vmtree.sh` and `peek.sh`, each 2–3 times between 07:57 and 07:59: `nsenter -t 1 -C unshare -m sh -c 'mkdir -p /tmp/cgroot; mount -t cgroup2 none /tmp/cgroot; <read memory.current/memory.max/memory.stat/cgroup.procs/cgroup.subtree_control of /wsl-user/*>; umount /tmp/cgroot'`.
   - This joins only PID 1's **cgroup** namespace, then a new private mount namespace.
   - It mounts a fresh cgroup2 view there and **only reads** files.
   - The first `umount` failed with "target is busy". That mount stayed in the private mount namespace and went away when the process exited.
3. A guest sampler (`gsampler.sh` → `nsenter -t 1 -C unshare -m sh gsampler-body.sh`) ran the same read-only mount and read `/wsl-user/memory.current` and `/wsl-user/distro-*/memory.{current,stat}` every 2 s:
   - first VM: about 07:59–08:23 (restarted a few times; each earlier instance was killed by me);
   - second VM: 08:26–08:44.
   - I stopped it at 08:44:21 when the coordinator asked.

**No file was written in the root namespace, in `/wsl-user`, or in other distros' cgroups.**

Writes that **did** have VM-wide or WSL-visible effect:

- `/sys/fs/cgroup/cgroup.subtree_control` of my distro's namespace root. That is the WSL-created `/wsl-user/distro-<N>`; I wrote `+cpu +memory +pids +io`, at 08:01:39 and at 08:28:09.
- `mkdir` of `wisp`, `wisp/engine` and container cgroups below it. These were still there when the VM panicked or was shut down.
- `/proc/sys/vm/compact_memory` once (08:15:14).
- `/proc/sys/vm/drop_caches` with `1`, once (08:41:55).
- `memory.reclaim`, `memory.max`, `memory.high`, `memory.swap.max` and `cpu.max` on my own `/wisp`.

**My reading [I]:**

- Read-only cgroup access is an unlikely cause of `E_UNEXPECTED`.
- The plan9/vsock failures began right after the 08:23:56 panic, before the second engine start. Host commit exhaustion and the panic are the more likely root cause.
- Leftover child cgroups under `distro-<N>` (`wisp/…`) could stop WSL from removing the distro's cgroup when the distro stops, because `rmdir` of a non-empty cgroup gives `EBUSY`. This was not tested. It is a reason for the agent to remove its cgroup subtree on shutdown.
- Production code must never use `nsenter -t 1`.

## Recommended defaults and the exact actions for `wisp-agent` (#23, #38, #39)

### Cgroup layout

Create this once per distro start, before containerd:

```sh
CG=/sys/fs/cgroup                                   # = /wsl-user/distro-<N>, the distro's cgroupns root
echo "+cpu +memory +pids +io" > $CG/cgroup.subtree_control
mkdir -p $CG/wisp/engine $CG/wisp/containers
echo "+cpu +memory +pids +io" > $CG/wisp/cgroup.subtree_control
echo "+cpu +memory +pids +io" > $CG/wisp/containers/cgroup.subtree_control
echo <agent-pid> > $CG/wisp/engine/cgroup.procs      # children (containerd, dockerd, shims) inherit
```

Notes:

- No processes may live in `/wisp` or `/wisp/containers` (the no-internal-process rule).
- Engine `daemon.json`: `{"cgroup-parent": "/wisp/containers", "exec-opts": ["native.cgroupdriver=cgroupfs"]}`.
  - **[I]** Only `/wisp` was tested as the parent. `/wisp/containers` works the same way with the cgroupfs driver, but #38 must verify it.
  - The extra level allows container-only knobs (`memory.high`) without throttling the engine.
- Start containerd and dockerd with a clean environment: no `XDG_RUNTIME_DIR` from WSL, explicit `PATH` and `TMPDIR`.
- After start, write `-999` to containerd's `/proc/<pid>/oom_score_adj` and `-500` to dockerd's. Give the agent itself `-999`.
- On engine stop:
  - stop containers;
  - `rmdir` the leftover `/wisp/containers/*`;
  - `rmdir /wisp/containers /wisp/engine /wisp` once they are empty. The agent's own exit is last, so it can move itself to `/non-systemd` first.

### Limit defaults

Config keys from #38:

| Key | Default | sysfs write | Rationale |
|---|---|---|---|
| `resources.memory_max` | **50 % of VM `MemTotal`**, floor 2 GiB (about 8 GiB on this 32 GB host) | `echo <bytes> > /sys/fs/cgroup/wisp/memory.max` | Stops Wisp alone from pushing `vmmemWSL` to the full VM size, which already caused a crash here. Page cache stays inside the cap. Users can set `unlimited` (→ `max`). |
| `resources.swap_max` | **0** | `echo 0 > /sys/fs/cgroup/wisp/memory.swap.max` | Gives a predictable OOM kill instead of swap thrash, as #38's acceptance criteria require (L1). Swap goes to `swap.vhdx` on the host disk. |
| `resources.memory_high` | **unset (`max`)** | only `/sys/fs/cgroup/wisp/containers/memory.high`, and only if `swap_max > 0` | L3b: on the engine without swap it stalls Docker. |
| `resources.cpus` | **unset (`max`)** | `echo "$((cpus*100000)) 100000" > /sys/fs/cgroup/wisp/cpu.max` | L4: accurate. |
| (internal) engine protection | `memory.low` 64 MiB on `/wisp/engine` **[I]** | `echo 64M > /sys/fs/cgroup/wisp/engine/memory.low` | Keeps reclaim from evicting the engine first. Not measured. |

`ApplyLimits` writes these files live; no restart is needed. If `memory.max` is lowered below `memory.current`, the kernel reclaims right away and may OOM-kill.

OOM events: watch `/sys/fs/cgroup/wisp/memory.events` with inotify on the file, or poll it. The `oom_kill` counter goes up there, and also in the per-container `memory.events`, which Docker uses for `OOMKilled`.

### Reclaim strategy (#39)

**Modes**

- **`light`**, the default action:
  ```sh
  f=$(awk '$1=="file"{print $2}' /sys/fs/cgroup/wisp/memory.stat)
  m=$(awk '$1=="file_mapped"{print $2}' /sys/fs/cgroup/wisp/memory.stat)
  req=$(( f - m - 64*1024*1024 ))      # keep mapped binaries + 64 MiB hot cache
  [ $req -gt $((128*1024*1024)) ] && echo "$req swappiness=0" > /sys/fs/cgroup/wisp/memory.reclaim
  ```
  - Treat `EAGAIN` as success.
  - Measured: 1.7 GB in 0.5 s, about 1.5 GB back to Windows in 6 s.
  - The `file_mapped` floor is **[I]**. Without it, the dockerd and containerd text pages were dropped and refaulted, costing about 1.3 s on the next call.
- **`full`**: `light`, then `echo 1 > /proc/sys/vm/compact_memory`.
  - Measured: 2.8 s of sys CPU and another ~445 MB returned on a fragmented VM.
  - Compaction is VM-wide but harmless to other distros.
  - **Do not use `drop_caches`**: it gave no better result than `memory.reclaim` here, and it evicts other distros' caches.

**Triggers** (policy in wispd, `resources.reclaim = off|gentle|aggressive`)

- After a pull, build, image load or `docker system prune` finishes, wait for 60 s with no API calls, then run `light`.
- `aggressive` also runs `light` every 5 min while `/wisp` `file` minus `file_mapped` is above 256 MiB, and `full` before an idle shutdown is skipped because containers still run.
- Rate limit: at most one `light` per 60 s and one `full` per 10 min.
- Log `memory.current` before and after, plus the `vmmemWSL` working set at +10 s.
- Do not rely on WSL's `autoMemoryReclaim`. It only helps when the whole VM is idle; a 10 %-of-one-core container blocks it. It stays on as a free backstop.

### `.wslconfig` / `kernelCommandLine`

**None is needed.** Optional and opt-in only (#34), described here but not tested:

- `[wsl2] memory=` to shrink the VM, which also caps the overhead of other distros;
- `[experimental] autoMemoryReclaim=gradual`, whose idle gate is the same [S].

## Open points

- `/wisp/containers` as `cgroup-parent`, and `memory.low` on the engine: verify in #38.
- `wisp-agent` RSS: measure in #42 against the remaining ADR-009 headroom.
- Terminating `wisp` while other distros keep the VM up, and the time from the last distro stopping to the VM stopping (`vmIdleTimeout`): not measured, because the VM crashed and was then shut down.
- BuildKit (`buildx`) builds: the static bundle has no buildx plugin, so only the legacy builder was tested. BuildKit inside dockerd runs in dockerd's cgroup (`/wisp/engine`) unless configured otherwise **[I]**. Check where its build-step cgroups land.
- `hcsdiag` and Hyper-V counters as a "VM memory" source: untested (need admin).
