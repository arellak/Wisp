# ADR-013: VM backend: WSL2 distro, own HCS VM, or both

- Status: Accepted (2026-12-11): option C, WSL2 for the MVP and an opt-in HCS backend after it. Decided by the owner.
- Amended (2026-12-12): the HCS backend is deferred past 1.0 and Wisp ships WSL2 only. Its broker ([#79](https://github.com/arellak/Wisp/issues/79)) and backend ([#80](https://github.com/arellak/Wisp/issues/80)) are closed as not planned until code signing exists and a concrete need appears. Decided by the owner.
- Issue: [#75](https://github.com/arellak/Wisp/issues/75)
- Research: [docs/research/hcs-backend.md](../research/hcs-backend.md). In this ADR, [M] means measured in the spike, [S] taken from a cited source, and [I] inferred.

## Context

ADR-002 runs the engine in a dedicated WSL2 distro. Hyperbutler (Apache-2.0, Go) shows the other route: a Linux VM of its own, booted through the Windows Host Compute Service (HCS), with:

- a SYSTEM broker service;
- a user-mode network stack;
- its own bind-mount file server with working inotify;
- a self-shrinking data disk.

It reports 319 MiB idle with the VM running, and works on Windows 11 Home. The owner pulled this question forward before more WSL-specific M1 work.

The spike found the following.

**Feasibility**

- [M] A Rust prototype using the `windows` crate booted a `LinuxKernelDirect` VM through `computecore.dll`:
  - WSL's kernel and a static musl `/init`;
  - the guest answered on vsock 0.55–0.93 s after `HcsCreateComputeSystem` (median 0.63 s);
  - upstream dockerd 29.10.2 answered `/_ping` over hvsock 1.57 s after create;
  - full Hyper-V was disabled; only Virtual Machine Platform was on.
- [M] With the memory hints (deferred commit, hot hint, cold discard hint) and `hv_balloon` free page reporting, an empty 1 GiB VM idles at 101 MiB private working set (4 GiB: 143 MiB). Freed guest memory returns within 10 s (working set) and 30 s (commit). Without the hints the whole VM is committed and nothing returns.

**Privileges**

- [M] Creating or enumerating a VM from a non-elevated token fails with `0x8037011B` (`HCS_E_ACCESS_DENIED`).
- [S] It needs admin or Hyper-V Administrators membership. That group is admin-equivalent in practice.
- [M] Connecting to the VM's hvsock services works unelevated when the VM document admits the user's SID. A descriptor admitting only `BA` is refused with `WSAEACCES`.
- So an HCS backend needs a privileged creator (a broker service), and everything else can run as the user.

**Prior art and ecosystem** [S]

- Docker Desktop (`com.docker.service`), WSL's `wslservice.exe`, Microsoft's new WSL containers (`wslc`, GA 2026-09-29) and Hyperbutler all use a SYSTEM service.
- Products that prioritise "no admin" (Podman, Rancher Desktop, Docker Desktop's per-user mode) default to WSL.
- Multipass 1.17 made HCS its default Windows driver; Lima has an experimental HCS mode.
- Docker Desktop's privileged components have about ten LPE CVEs from 2020 to 2025: path and link races, pipe squatting, installer ACLs.

**Policy and platform** [S][I]

- WSL is governed by Intune/ADMX policies and the Defender WSL plugin. An HCS VM is outside that governance.
- Installing a service needs admin, but registering a WSL distro does not.
- `LinuxKernelDirect` is x64-only; ARM64 needs UEFI boot.
- HCS behaviour ships with cumulative updates.

**WSL's costs** [M]

- The shared VM crashed under host commit pressure and broke every distro until `wsl --shutdown` (#78).
- The cgroup root is shared, and controllers must be enabled VM-wide (#22).
- WSL's own reclaim waits for the whole VM to be idle (ADR-012).
- `.wslconfig` is global (#34).
- The VHDX never shrinks (#35).
- 9P bind mounts are slow and have no inotify (#20).
- NAT and mirrored networking have VPN edge cases (#21).

## Options

### A. WSL2 distro only (ADR-002 as is)

- **No admin and no service of ours** where WSL already exists. WSL policy, Defender and firewall integration apply. ARM64 works. Microsoft maintains the kernel.
- The shared-VM problems stay:
  - a crash domain shared with the user's distros (#78);
  - a VM-global cgroup root and `.wslconfig` (#22, #34);
  - the VM floor whenever other distros run.
- #20, #21 and #35 must be mitigated inside WSL's model.

### B. Own HCS VM only

- Full ownership: kernel, cgroup root, memory size and reclaim parameters, disk format and shrinking, transport target, crash domain. "0 MB when stopped" is literally true.
- Costs:
  - a SYSTEM broker that is an LPE surface;
  - an admin install, plus admin for broker upgrades and uninstall;
  - outside WSL policy, which can look like evasion on managed machines;
  - no install path for developers without local admin, even where WSL exists;
  - no ARM64 without a UEFI boot path;
  - our own kernel and GPL source bundle;
  - our own network stack and file server.
- [I] About 21–35 extra engineer-weeks before parity, plus ongoing kernel and broker maintenance.
- Hyperbutler already occupies this niche: Apache-2.0, feature-rich, 24 h soak tested.

### C. Both, behind `wisp-platform`

- WSL2 is the default backend, and an HCS "dedicated VM" backend is added as a second `EngineHost` implementation (ADR-007).
- The guest image recipe, `wisp-agent`, the vsock transport, the file server and the user-mode network stack are designed once and shared.
- The cost is two backends to test. The benefit is that each user gets the trade-off that fits their machine.

## Recommendation

**Option C, staged: WSL2 first, HCS second.**

1. **The MVP (M1–M4) ships on WSL2, as planned.** The decisive reasons are permissions and governance:
   - zero admin and zero privileged code of ours where WSL exists;
   - Microsoft's policy surface applies;
   - ARM64 is possible.
   These matter most for the corporate developers who make up much of Docker Desktop's paying base, and they are what a first release can least afford to get wrong. The WSL-specific M1 issues (#22–#32) are unblocked.
2. **The guest side becomes VM-neutral now, at low cost:**
   - `wisp-agent` must not assume WSL. Its control channel and data transport work over plain AF_VSOCK, and it can run as the child of a minimal init (or as PID 1). It owns a cgroup subtree whether that is the VM root (HCS) or the distro's namespace (WSL).
   - The `distro/` recipe stays the single source of the guest's contents.
   - ADR-011's hvsock transport is reused as is.
3. **Bind mounts (#74) and networking (#21, #28) are built as vsock-based, backend-neutral services:**
   - a FUSE file server served by wispd;
   - a user-mode network path for published ports and `host.docker.internal`.
   They fix #20 and #21 on WSL and are exactly what an HCS backend needs. [I] That is most of the user-visible HCS gain without the broker.
4. **The HCS backend follows as an opt-in "dedicated VM" mode, after the MVP**, scheduled with M7. Preconditions:
   - a broker ADR (ADR-014) with Hyperbutler-style rules: typed verbs only, no caller paths, handles, first-instance per-user pipes, pinned images, lease-based lifetime, orphan sweep;
   - #77's security review of that broker;
   - code signing (#56);
   - a per-machine installer variant.
5. **Flip to HCS-first** (re-decide this ADR) if any of these happens:
   - #42 or field reports show the shared WSL VM causing repeated failures (#78-like crashes), or Wisp's WSL footprint exceeding ADR-009 because of the VM floor;
   - the vsock file server and user-mode network cannot fix #20 and #21 inside WSL;
   - Microsoft restricts third-party distros or `wslc` absorbs the WSL route;
   - the owner decides that the target user is on an unmanaged machine and accepts an admin install with a SYSTEM service as the product model, as Docker Desktop's all-users install does.

If the owner prefers **B** anyway, the re-plan list below applies in full, and the HCS-only rows become blocking for M1.

## Consequences

**Positive**

- No privileged code ships in the MVP. The zero-admin path stays, and so does ARM64 (#67).
- The isolation problems (#78, #22, #34) get a planned exit instead of a rewrite. The HCS backend reuses the agent, image recipe, transport, file server and network stack.
- The FUSE file server and user-mode networking improve WSL users' experience too.

**Negative**

- The shared-VM risks stay for the MVP. They are mitigated by ADR-012's caps and reclaim, and by `wisp doctor` detecting a broken WSL service.
- Two backends eventually means two test matrices, and the HCS one needs real hardware (Home and Pro).
- Wisp is later than Hyperbutler in the "no WSL" niche. [I] Its differentiation is the resource lifecycle (lazy start and idle shutdown to 0 MB; Hyperbutler keeps its VM running), the Slint GUI and tray, the zero-admin WSL path, and macOS later.

**Neutral**

- ADR-002's alternatives text is corrected: an HCS VM does not need the Hyper-V feature or Windows Pro. Virtual Machine Platform suffices, and Home works [M][S].

### ADR changes

- **ADR-002:** keep the decision. Fix the HCS alternative's wording. Reference this ADR.
- **ADR-015:** the HCS helper and broker are Go, in a separate process; everything else stays Rust.
- **ADR-003:** unchanged for C's MVP. The HCS backend adds a broker service, the first exception to "no elevation", which needs its own ADR (ADR-014).
- **ADR-007:** `EngineHost` gets a second implementation (`hcs`). Add an optional broker client behind it. `HostPaths` maps to the file-server mount on both backends.
- **ADR-010:** the recipe also emits an HCS image: a stage-1 initramfs plus a read-only system disk plus a data disk. `wsl.conf` applies to WSL only.
- **ADR-011:** under HCS the VM's `RuntimeId` is known, so the registry discovery and stdio fallback are WSL-only. The control channel moves to vsock on HCS.
- **ADR-012:** the cgroup layout and reclaim apply unchanged. On HCS, add VM-level parameters: memory hints, `page_reporting_order=0`, `swiotlb=noforce`, VM size.

## Re-plan

### Under the recommendation (C), now

| Issue | Change |
|---|---|
| #75 | closes with this ADR once decided; WSL M1 issues unblocked |
| #23 wisp-agent | agent must also run without `wsl.exe` (vsock control channel option, init-child mode) |
| #74 fast bind mounts | design as a vsock FUSE server usable on WSL and HCS; raise to P1 because it also solves #20 |
| #21, #28 | prefer a user-mode port and host-gateway path that is backend-neutral |
| #42 | also measure the WSL VM floor with no other distro running, which is the input to trigger 5 |
| #70 / #71 macOS | note shared design: kernel + initrd, vsock, own file server, user-mode net |
| ADR-002 | wording fix (Pro / Hyper-V claim) |

### If HCS is chosen (all of B; for C, when the HCS backend is scheduled)

**Changed**

| Issue | Change |
|---|---|
| #24 wispd WSL backend | B: replaced by the HCS backend. C: unchanged, plus a new HCS backend issue |
| #23 wisp-agent | runs in the VM under a stage-1 init; owns the real cgroup root; control over vsock |
| #22 distro build (closed) | follow-up: emit initramfs + system disk; a WSL-free build path |
| #26 relay | dial the owned `RuntimeId`; B: drop discovery and the stdio fallback |
| #27 path translation | Windows paths map to file-server shares (`/mnt/wisp/<share>`), not `/mnt/c` |
| #28 `host.docker.internal` | served by the netstack's host gateway |
| #20 bind mounts | solved by the file server (new issue below) |
| #38 caps | VM size + cgroups at the VM root |
| #39 reclaim | VM parameters (hints, reporting order) + ADR-012 cgroup reclaim; WSL `autoMemoryReclaim` irrelevant |
| #40 disk | sparse 1 MiB-block VHDX, `AlwaysAllowSparseFiles`, `fstrim`, free-space guard |
| #41 metrics | exact `vmmem` / `vmwp` attribution (own PIDs) |
| #42 benchmark | both backends |
| #30 doctor, #54 troubleshoot | checks for VMP, `vmcompute`, broker service and version gap, and `0x8037011B` |
| #32 integration tests | real HCS hardware (Home + Pro), two-account isolation tests |
| #58 installer | per-machine MSI: enable VMP, install the broker, one UAC prompt (C: a second installer variant) |
| #60 auto-update | broker updates need admin; kernel and image updates with GPL source assets |
| #61 uninstall | removing the service needs admin |
| #62 docs | admin, policy and edition requirements per backend |
| #56 code signing | becomes P0: a SYSTEM service and a per-machine MSI |
| #77 security review | the broker must be reviewed before any release that ships it; becomes P0 for HCS |
| #67 ARM64 | blocked for HCS until a UEFI boot path exists |
| #76 Explorer access | no `\\wsl.localhost` on HCS; needs its own mechanism |
| #12 Docker Desktop side by side | no shared WSL state; port shadowing remains |

**Obsolete under B (still WSL-backend-only under C)**

| Issue | Change |
|---|---|
| #34 `.wslconfig` limits | obsolete: we size our own VM |
| #35 VHDX never shrinks | obsolete: our sparse VHDX; folds into #40 |
| #78 shared-VM incident | obsolete: own crash domain |
| #21 port edge cases | NAT and mirrored issues obsolete; the netstack's own port issues replace them |
| #72 `\\wsl.localhost` bind mounts | only when WSL is installed; the file server could serve UNC paths |

**Unchanged:** #25, #29, #31, #36, #37, #44–#53, #57, #59, #63–#66, #68, #69, #73.

**Newly needed**

1. ADR-014 + implementation: HCS access broker service, in Go on `hcsshim` ([ADR-015](015-implementation-language.md)). Verbs, pipe ACLs, data dir by handle, image pin, lease, orphan sweep, fuzzing, two-account tests.
2. Guest kernel: pinned Alpine `linux-virt` (or own config) with modules; GPL source bundle in releases.
3. Guest image build: stage-1 initramfs + erofs/ext4 system disk from `distro/`; build without WSL.
4. `wisp-platform::hcs`: the `EngineHost` side in Rust, talking to the Go helper over typed IPC (ADR-015); the helper does VM lifecycle, `ShouldTerminateOnLastHandleClosed`, pause/resume and the VM document template.
5. User-mode network stack: decide gvproxy sidecar (Go, allowed by ADR-015) vs Rust (`smoltcp`); published ports, DNS through the Windows resolver, host gateway, IPv6.
6. File server: FUSE over hvsock with inotify replay (shared with #74).
7. Data disk: sparse VHDX creation (virtdisk), discard, free-space guard.
8. HCS compatibility rig: Windows 11 Home and Pro on real hardware; re-run after cumulative updates.
9. Installer variant: Virtual Machine Platform enablement with reboot handling.

## Alternatives considered

- **Join the user to Hyper-V Administrators instead of a broker** (Lima, Podman `hyperv-prep`, Hyperbutler's developer mode). Rejected for end users: the group is admin-equivalent, and the power applies to every program the user runs. Acceptable as a developer mode for spikes.
- **Use WSL's kernel in place for the HCS VM.** It avoids shipping a GPL binary, and [M] it boots. Rejected as the product path:
  - it requires WSL to be installed;
  - it changes under us with WSL updates;
  - its netfilter and bridge parts are modules that WSL ships separately.
  It stays useful for spikes.
- **HCN NAT networking.** Rejected as the default: it needs the group or the broker, creates host-wide state that can collide with WSL, Docker Desktop and VPN subnets, and gives no DNS.
- **Building on `wslc`.** Not an option today: it is a container runtime with its own CLI, not a VM host for our engine, and it has no Compose. Watch it as a competitor and as a policy signal.
