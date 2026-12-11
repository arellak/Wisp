# Research: a dedicated HCS VM instead of the WSL2 distro (#75)

Issue: #75. Feeds: [ADR-013](../adr/013-vm-backend.md). Related: #3 / ADR-002 (engine runtime), ADR-003 (process model), ADR-007 (platform abstraction), ADR-009 (budget), ADR-010 (distro image), ADR-011 (transport), ADR-012 (limits and reclaim), #20, #21, #34, #35, #74, #78.

Date: 2026-12-11. Status: done. The open points are listed at the end.

Every finding is tagged:

- **[M]** measured in this spike, on this machine.
- **[S]** read in a source: Microsoft docs, the Hyperbutler repository or its write-up, or another project's docs. A link is given.
- **[I]** inferred. Not measured, not stated by a source.

"Hyperbutler" means [github.com/Higangssh/hyperbutler](https://github.com/Higangssh/hyperbutler) at commit `6c0fa0b` (2026-12-09, v0.3.0). "The write-up" means the author's post [*I built a lightweight Docker engine for Windows: no WSL, 322 MiB idle*](https://dev.to/higangssh/i-built-a-lightweight-docker-engine-for-windows-no-wsl-322-mib-idle-4702) (dev.to, posted Nov 3, most likely 2026).

## TL;DR

1. **[M] A Rust process booted a Linux VM through `computecore.dll` on the first try.** It used the `windows` crate (`Win32_System_HostComputeSystem`), a schema 2.1 document with `LinuxKernelDirect`, WSL's own kernel and a 0.6 MB initramfs with a static musl `/init`. The guest's init answered on AF_VSOCK **0.55–0.93 s after `HcsCreateComputeSystem`** (median 0.63 s, n=5, 1 GiB / 2 vCPU, 50 ms connect probe).
2. **[M] Upstream dockerd 29.10.2 ran in the same kind of VM.** With the Moby static binaries in the initramfs, `GET /_ping` over hvsock answered **1.57 s after `HcsCreateComputeSystem`**. A new connection plus `/_ping` took p50 2.0 ms and p99 6.7 ms (n=200).
3. **[M] Creating a VM needs elevation or Hyper-V Administrators. Using one does not.**
   - A medium-integrity token with Administrators set to deny-only got `0x8037011B` (`HCS_E_ACCESS_DENIED`) from both `HcsCreateComputeSystem` and `HcsEnumerateComputeSystems`.
   - The same token connected to the VM's hvsock service in 4.9 ms when the VM document's `ConnectSecurityDescriptor` named the user's SID.
   - With a descriptor that admits only `BA`, the connect failed with `WSAEACCES` (10013).
   - So a privileged component must create the VM, and the user's own process can carry all the traffic. That is the broker model of Hyperbutler and of Microsoft's own WSL containers.
4. **[M] Memory behaves well, but only with the memory hints.**
   - With `EnableDeferredCommit`, `EnableHotHint` and `EnableColdDiscardHint`, `vmmem` committed only what the guest touched. A 1 GiB guest idled at **101 MiB private working set**, plus 4.6 MiB for `vmwp.exe`.
   - After the guest touched and freed 600 MiB, the working set was back to idle after 10 s, and commit after 30 s.
   - Without the hints, `vmmem` committed the full 1026 MiB at boot and returned nothing.
   - `swiotlb=noforce` saved 64 MiB at boot (190 → 126 MiB).
   - `page_reporting.page_reporting_order=0` ended 15 MiB lower than the default order 9 (101 vs 116 MiB).
   - A 4 GiB guest idled at 143 MiB.
5. **[M] dockerd idle:** `vmmem` private WS was 311 MiB with a 2 GiB guest. 162 MiB of that was the initramfs (`Shmem`), which a read-only system disk turns into reclaimable cache. **[I]** With a system disk, a 2 GiB guest running dockerd and containerd should idle at about 150 MiB plus `vmwp`. That is inside ADR-009's ≤ 200 MB.
6. **[S] Hyperbutler shows the whole product is feasible.** It is about 1,150 files of Go and has a SYSTEM broker, gVisor netstack networking, a FUSE file server over hvsock, a sparse data disk, a WebView2 GUI and a 24 h soak. It is also a measure of the work: every one of those parts had to be built.
7. **[S] The ground moved in 2026.**
   - **Microsoft shipped WSL containers (`wslc`) GA on 2026-09-29.** It uses the same broker plus per-user session design: a privileged `wslservice.exe` creates VMs through HCS, and a user-level `wslcsession.exe` does the rest. It also has user-mode networking ("Consommé") and virtiofs shares.
   - **Canonical Multipass 1.17 made HCS its default Windows driver**, "on all editions of Windows… including Windows Home".
   - **Lima** has an experimental `hcs` mode that requires Hyper-V Administrators and an admin shell.
   - HCS is no longer a Hyperbutler-only path. Microsoft is also now a direct competitor on top of WSL.
8. **Recommendation, written up in ADR-013:** both backends behind `wisp-platform`.
   - **WSL2 stays the MVP backend.** It needs no admin when WSL is already present, no privileged service of our own, and it is governed by the WSL policies that IT already manages.
   - The guest side is made VM-neutral now: one Alpine image recipe, `wisp-agent` as init, all transport on vsock.
   - **The HCS backend is built next, as an opt-in "dedicated VM" mode.** It goes behind a broker, after #77, with the file server and network stack designed so the WSL backend can use them too.
   - The ADR lists what would flip the order to HCS-first.

## Environment

| Item | Value |
|---|---|
| Host | Windows 11 Pro 10.0.26300, 32 GB RAM, 12 logical CPUs |
| Windows features **[M]** | `VirtualMachinePlatform` Enabled, `HypervisorPlatform` Enabled, `Microsoft-Windows-Subsystem-Linux` Enabled, **`Microsoft-Hyper-V-All` Disabled** (no `vmms`). `vmcompute` and `hns` running (Manual). |
| Account **[M]** | Local admin; **not** in Hyper-V Administrators (`S-1-5-32-578`, group empty). The spike shell was **elevated** (`net session` succeeds, High IL). |
| WSL | 3.0.5.0, kernel 6.18.58.1-microsoft-standard-WSL2. Not used except to read its kernel file. No distro was touched, and `wsl --shutdown` was never run. |
| Toolchain | Rust 1.100.1 (msvc + `x86_64-unknown-linux-musl`, linked with `rust-lld`), `windows` 0.62.2, `libc` 0.2.191 |
| Guest kernel | `C:\Program Files\WSL\tools\kernel` (bzImage, 15.8 MB), booted from a copy and once in place |
| Engine | Moby static 29.10.2 (`docker-29.10.2.tgz`, SHA256 `6813af07…5501d9`, the pin in `distro/versions.toml`) |

Because the shell was elevated, the "standard user" probe ran as a child process with a restricted token: `CreateRestrictedToken(DISABLE_MAX_PRIVILEGE | LUA_TOKEN)`, `BUILTIN\Administrators` and `S-1-5-114` set to deny-only, and integrity Medium (`S-1-16-8192`). For access checks against groups, that is what a UAC-filtered token looks like. It is the same method as `runas /trustlevel:0x20000` in [transport.md](transport.md).

Not done, on purpose:

- no UAC prompt;
- no Windows feature change;
- no service installed;
- no change to group membership, so the "Hyper-V Administrators, unelevated" case comes from sources.

## Method: what was run and what was read

**Run [M]:** a throwaway prototype in `.cache/research-hcs/proto` (git-ignored, not committed):

- `hcs-guest-init` is a static musl binary used as `/init`. It mounts `/proc`, `/sys`, `/dev` and `/tmp`, listens on AF_VSOCK port 5000, and answers these commands:
  - `INFO`: kernel, `/proc/config.gz` checks, `dmesg` lines;
  - `MEM`;
  - `FILL n`: mmap, touch and munmap n MiB;
  - `SINK` and `SOURCE`: throughput;
  - `PS`;
  - `POWEROFF`.
- With `wisp.dockerd=1` on the command line, it also mounts cgroup2 and tmpfs, starts `dockerd --iptables=false --bridge=none`, and relays vsock port 2375 to `/run/docker.sock`.
- `hcs-proto` (Windows):
  - writes the newc initramfs;
  - builds the HCS document;
  - calls `HcsGrantVmAccess`, `HcsCreateComputeSystem`, `HcsStartComputeSystem`, `HcsGetComputeSystemProperties` (`RuntimeId`) and `HcsWaitForComputeSystemExit` / `HcsTerminateComputeSystem`;
  - dials hvsock;
  - samples the new `vmmem` and `vmwp.exe` processes with `GetProcessMemoryInfo` (`PROCESS_MEMORY_COUNTERS_EX2`: working set, private working set, private commit);
  - spawns the restricted-token probe.
- Every VM was powered off from inside the guest, or terminated. `hcsdiag list` was empty after each batch.
- One run was killed by mistake: the host process was ended while its VM was running. The VM went to `Unknown` and then disappeared, because `ShouldTerminateOnLastHandleClosed` did its job.

**Read [S]:**

- Hyperbutler:
  - ADRs 0001–0007 and 0010;
  - `docs/requirements.md` (skimmed), `docs/status.md`, `docs/compare-docker-desktop.md`;
  - research notes on idle memory, guest networking and bind mounts;
  - `internal/vm`, `internal/vmtemplate`, the broker sections and `spike/hcs`.
- The write-up.
- Microsoft's HCS reference and schema reference, the WSL Intune and enterprise docs, the `wslc` architecture post, Docker Desktop's permission docs, and the Podman, Rancher Desktop, Multipass and Lima docs. These were read by a sub-agent and spot-checked; the links are inline.
- Wisp's own ADR-002/003/007/009/010/011/012, [transport.md](transport.md) and [memory.md](memory.md).

## Measurements [M]

### Boot

Each time is from just before `HcsCreateComputeSystem`. The default command line was `quiet rdinit=/init panic=-1`. "Ready" means the first successful hvsock connect plus the guest's `HELLO`. The connect timeout was 50 ms, so ready can be up to 50 ms late; for the first five runs it was 250 ms. Guest uptime is taken from the `HELLO`.

| Run | Guest | Create done | Start done | Ready | Guest uptime at listen |
|---|---|---|---|---|---|
| 5 runs, 250 ms connect timeout | 1 GiB / 2 vCPU, 0.6 MB initramfs | 61–88 ms | 98–128 ms | 633–937 ms | 300–530 ms |
| 5 runs, 50 ms connect timeout | same, plus `swiotlb=noforce` etc. | 59–92 ms | 97–151 ms | **553–930 ms (median 631)** | 220–380 ms |
| With serial console (`console=ttyS0`, COM1 pipe) | same | 105 ms | 148 ms | 1487 ms (first serial line at 684 ms) | 680 ms |
| 4 GiB / 4 vCPU | same | 118 ms | 198 ms | 1020 ms | 420 ms |
| **dockerd** | 2 GiB / 2 vCPU, 169 MB initramfs (Moby binaries) | 110 ms | 351 ms | init 1387 ms, **dockerd `/_ping` 1567 ms** | 610 ms |

- A clean `POWEROFF` from the guest until `HcsWaitForComputeSystemExit` returned took 61–192 ms.
- The serial console is slow (8250 emulation): +0.5 s with `loglevel=6`. Release builds should not attach one, as Hyperbutler's ADR 0004 decision 7 also concluded.
- A big initramfs costs time (start 351 ms, guest uptime 610 ms) as well as memory. See the next table.

### Memory

Private WS is the private working set, the ADR-009 metric. Commit is private bytes.

| Run | `vmmem` at boot (WS / commit) | idle (WS / commit) | `vmwp.exe` private WS |
|---|---|---|---|
| 1 GiB, hints on, no `swiotlb=noforce` | 190 / 190 MiB | not sampled | 4.5 MiB |
| 1 GiB, hints on, `swiotlb=noforce page_reporting_order=0` | 126 / 126 | **101 / 102** (from +5 s; commit from +30 s) | 4.6 |
| 1 GiB, **hints off** | 126 / **1026** | 126 / 1026 | 4.6 |
| 4 GiB / 4 vCPU, hints on | 194 / 195 | **143 / 144** | 4.8 |
| **2 GiB, dockerd + containerd idle**, binaries in initramfs | 456 / 457 | **311 / 312** (+50 s) | 4.6 |

Reclaim after `FILL 600` (the guest touches 600 MiB and frees it):

| Setting | after fill | +5 s | +10 s | +15 s | +30 s | +60 s |
|---|---|---|---|---|---|---|
| hints, `page_reporting_order=0` | 697 / 699 | 170 / 699 | **101** / 699 | 101 / 699 | 101 / **102** | not sampled |
| hints, default order 9 | 700 / 701 | 208 / 701 | 120 / 701 | 116 / 701 | 116 / **116** | 116 / 116 |
| no hints | 690 / 1026 | 690 / 1026 | 690 / 1026 | 690 / 1026 | 690 / 1026 | **690 / 1026** |

The guest kernel log confirms the mechanism:

- `hv_balloon: Using Dynamic Memory protocol version 2.0`
- `Free page reporting enabled`
- `hv_balloon: Cold memory discard hint enabled with order 0` (or `order 9` without the parameter)

Without the hints, only the first line appears.

dockerd idle, inside the guest:

- `MemTotal` 1971 MiB, `Shmem` 162 MiB (the unpacked Moby binaries);
- dockerd RSS 79 MiB (anon 16 MiB), containerd RSS 36 MiB (anon 8 MiB).

**[I]** The rest of `vmmem` is the kernel, `mem_map`, page tables and slab.

### hvsock throughput and latency (1 GiB guest, prototype without tokio)

| | Value |
|---|---|
| 1 GiB host → guest | 1.26 and 1.67 GiB/s |
| 1 GiB guest → host | 0.90 and 0.90 GiB/s |
| New connection + 1-line `HELLO` | p50 1.30 ms, p99 2.41 ms (n=200) |
| New connection + `GET /_ping` to dockerd (through the guest relay) | p50 2.01 ms, p99 6.73 ms (n=200) |

These are in the range ADR-011 measured against the WSL VM: 0.80–1.26 GB/s, and 1.71–2.12 ms p50 for `/_ping` on a new connection through pipe and relay. The transport does not change between backends.

### Privileges

The VM was created elevated. Each probe ran from the restricted token described in Environment.

| Call | Result |
|---|---|
| `HcsEnumerateComputeSystems("{}")` | **`0x8037011B`** "Insufficient privileges. Only administrators or users that are members of the Hyper-V Administrators user group are permitted to access virtual machines or containers… https://aka.ms/hcsadmin" |
| `HcsCreateComputeSystem` (same document, new id) | **`0x8037011B`** (same text) |
| `HcsOpenComputeSystem(id, GENERIC_READ)` on the running VM | `0x80070057` (E_INVALIDARG). The access check hides the system. |
| `HcsGrantVmAccess(vmId, <file the user owns>)` | OK. It only edits the file's ACL. |
| hvsock connect to `{RuntimeId, 00001388-facb-…}`, `ConnectSecurityDescriptor = D:P(A;;FA;;;<user SID>)` | **OK, 4.9 ms**, `HELLO` received |
| hvsock connect to `{RuntimeId, 00001389-facb-…}`, `ConnectSecurityDescriptor = D:P(A;;FA;;;BA)` | **`WSAEACCES` (10013)**. The deny-only Administrators group does not count. |

Two other findings, both from the elevated run:

- **`HcsGrantVmAccess` was not needed** for kernel and initrd files under `G:\dev\…`. Without the grant, the VM booted.
- **WSL's kernel can be booted in place** from `C:\Program Files\WSL\tools\kernel` without a grant. Only read access is needed, and nothing in WSL's folder was changed.

## Prototype: the key code

These are excerpts. The full code was about 770 lines (host) and 360 lines (guest) in `.cache/research-hcs/proto` and is not committed.

The VM document as built by the prototype (schema 2.1; field names from the [schema reference](https://learn.microsoft.com/en-us/virtualization/api/hcs/schemareference)):

```json
{
  "SchemaVersion": { "Major": 2, "Minor": 1 },
  "Owner": "wisp-hcs-spike",
  "ShouldTerminateOnLastHandleClosed": true,
  "VirtualMachine": {
    "StopOnReset": true,
    "Chipset": { "LinuxKernelDirect": {
      "KernelFilePath": "G:\\…\\vm\\wsl-kernel",
      "InitRdPath": "G:\\…\\vm\\initrd.cpio",
      "KernelCmdLine": "quiet rdinit=/init panic=-1 swiotlb=noforce page_reporting.page_reporting_order=0"
    } },
    "ComputeTopology": {
      "Memory": { "SizeInMB": 1024, "AllowOvercommit": true,
                  "EnableDeferredCommit": true, "EnableHotHint": true, "EnableColdDiscardHint": true },
      "Processor": { "Count": 2 }
    },
    "Devices": { "HvSocket": { "HvSocketConfig": {
      "DefaultBindSecurityDescriptor": "D:P",
      "DefaultConnectSecurityDescriptor": "D:P",
      "ServiceTable": {
        "00001388-facb-11e6-bd58-64006a7986d3": { "BindSecurityDescriptor": "D:P",
                                                  "ConnectSecurityDescriptor": "D:P(A;;FA;;;S-1-5-21-…-1001)" }
      }
    } } }
  }
}
```

The service id for AF_VSOCK port `p` is `HV_GUID_VSOCK_TEMPLATE` with `data1 = p`. The table lives in the VM's own document, so nothing is written to `HKLM\…\GuestCommunicationServices`.

HCS calls (synchronous use of the operation API):

```rust
fn hcs_call(name: &str, f: impl FnOnce(HCS_OPERATION) -> windows::core::Result<()>) -> Result<String, String> {
    let op = unsafe { HcsCreateOperation(None, None) };
    if let Err(e) = f(op) {
        unsafe { HcsCloseOperation(op) };
        return Err(format!("{name}: {}", hr_text(&e)));
    }
    let mut doc = PWSTR::null();
    let r = unsafe { HcsWaitForOperationResult(op, 120_000, Some(&mut doc)) };
    let text = take_pwstr(doc); // LocalFree
    unsafe { HcsCloseOperation(op) };
    r.map(|()| text).map_err(|e| format!("{name}: {} {text}", hr_text(&e)))
}

let mut h = HCS_SYSTEM::default();
hcs_call("HcsCreateComputeSystem", |op| unsafe {
    h = HcsCreateComputeSystem(&HSTRING::from(id), &HSTRING::from(doc), op, None)?;
    Ok(())
})?;
hcs_call("HcsStartComputeSystem", |op| unsafe { HcsStartComputeSystem(h, op, PCWSTR::null()) })?;
let props = hcs_call("HcsGetComputeSystemProperties", |op| unsafe {
    HcsGetComputeSystemProperties(h, op, PCWSTR::null())
})?; // contains "RuntimeId":"<guid>", the VmId for AF_HYPERV
```

The host side of hvsock:

```rust
let s = socket(AF_HYPERV as i32 /* 34 */, SOCK_STREAM, HV_PROTOCOL_RAW as i32)?;
setsockopt(s, HV_PROTOCOL_RAW as i32, 1 /* HVSOCKET_CONNECT_TIMEOUT */, Some(&50u32.to_le_bytes()));
let addr = SOCKADDR_HV {
    Family: ADDRESS_FAMILY(34),
    Reserved: 0,
    VmId: runtime_id,
    ServiceId: GUID { data1: port, ..HV_GUID_VSOCK_TEMPLATE },
};
connect(s, &addr as *const _ as *const SOCKADDR, size_of::<SOCKADDR_HV>() as i32);
```

The guest side of vsock, in `/init`:

```rust
let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
let mut addr: libc::sockaddr_vm = std::mem::zeroed();
addr.svm_family = libc::AF_VSOCK as _;
addr.svm_cid = libc::VMADDR_CID_ANY;
addr.svm_port = 5000;
libc::bind(fd, &addr as *const _ as *const libc::sockaddr, size_of::<libc::sockaddr_vm>() as _);
libc::listen(fd, 16);
```

The newc initramfs is about 25 lines of Rust: directories, `dev/console` as a character device 5:1 (needed for `/init`'s stdio before devtmpfs), `/init`, and optionally the Moby binaries under `usr/local/bin`. No Linux tooling was needed on the host. The guest was cross-built on Windows with `rust-lld` and `+crt-static`.

## Answers

### 1. Privileges

**Who may create a compute system.**

- [M] Only an elevated administrator, or (per [S]) a member of **Hyper-V Administrators** (`S-1-5-32-578`).
- There is no special privilege such as `SeCreate…`. The check is a group check inside `vmcompute`, and it returns `HCS_E_ACCESS_DENIED` `0x8037011B`. See the [HCS HRESULT reference](https://learn.microsoft.com/en-us/virtualization/api/hcs/reference/hcshresult) and the measured message above.
- [S] Hyperbutler measured that Hyper-V Administrators membership alone, unelevated, boots the VM after a sign-out and sign-in (ADR 0002, open question (b)).
- [S] Lima's `hcs` mode documents the same group requirement, and additionally an admin shell ([lima hcs.md](https://github.com/lima-vm/lima/blob/master/website/content/en/docs/config/vmtype/hcs.md)).
- [S] There is no per-VM ACL route: `HcsCreateComputeSystem`'s `securityDescriptor` is "Reserved for future use, must be NULL" ([reference](https://learn.microsoft.com/en-us/virtualization/api/hcs/reference/hcscreatecomputesystem)).

**Why not just join the group.**

- [S] Hyper-V Administrators is treated as admin-equivalent in practice. Its members configure what host files a VM opens, so every program the user runs inherits that power.
- That is why Hyperbutler rejects it for end users (ADR 0004 option A), and why pentest references list it as a privilege-escalation group ([HackTricks](https://book.hacktricks.xyz/windows-hardening/active-directory-methodology/privileged-groups-and-token-privileges)).

**What the unprivileged user can still do.** [M]

- It can connect to the VM's hvsock services, if the VM document admits its SID.
- It can grant a VM access to a file it owns.
- It cannot enumerate, open, create or stop a VM.

**How Hyperbutler's broker is scoped.** [S] (ADR 0004, `internal/broker`)

- A Windows service running as **SYSTEM**. A virtual service account was tried and blocked by file-access design issues, and is deferred.
- It is the only HCS caller. Its pipe endpoint accepts seven typed, versioned, length-limited verbs:
  - start
  - stop
  - status
  - resize within fixed limits
  - pause/resume (for the free-space guard)
  - version
  - open the caller's per-user endpoint
- It accepts no paths, no kernel command line, no share definitions and no HCS JSON. It renders the document from a fixed template. Network settings arrive as typed fields: IPv4, an MTU range, flags.
- **Caller identity** comes from the pipe token, never from the message.
- **Per-user endpoints** have an ACL for that user only and a random name. They are created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, against pipe squatting. The client checks that the pipe owner is SYSTEM or a service SID before it dials at impersonation level.
- **The data directory is passed as a handle.** The broker rejects reparse points, network volumes, foreign owners and broad ACLs. It opens `data.vhdx` relative to the handle with `OBJ_DONT_REPARSE`, and checks that it is a real VHDX and not a differencing disk pointing at a parent the user cannot read.
- **The guest image** is opened only from the broker's own Program Files folder, pinned by a SHA-256 compiled into the broker.
- **Each VM's hvsock services** carry a connect descriptor for the owner's SID only, plus a per-VM secret on the kernel command line.
- **The data plane never runs in the broker:** file server, netstack and Docker API proxy all live in the user's process.
- **Lifetime:**
  - the creating connection is a lease, and closing it terminates the VM;
  - `ShouldTerminateOnLastHandleClosed` is set;
  - at start, the broker sweeps owner-tagged orphans.
- A dependency budget (Go stdlib plus `x/sys`), a fuzzed decoder, and an adversarial review on every change.
- The ADR's review log runs to about 1,300 lines of findings, for example differencing-disk parent reads and handles opened before an ACL fix. **[I]** That is a fair estimate of what a broker costs to get right.

**Windows 11 Home.** [S][M]

- Hyperbutler (ADR 0001/0002) and [Multipass 1.17](https://github.com/canonical/multipass/blob/main/docs/reference/release-notes/1.17.0.md) both run HCS Linux VMs on Home with **only Virtual Machine Platform**.
- [M] This machine has the full Hyper-V feature **disabled**, with only VMP and HypervisorPlatform enabled, and the VM booted. So the edition is not the gate; VMP plus the group check are.
- [S] ADR-002's claim that a HCS VM "needs Hyper-V (Windows Pro)" is wrong.

### 2. Rust feasibility

[M] Yes, and it is cheap.

- The `windows` crate exposes every HCS function as a safe-ish wrapper that returns `Result`, along with `SOCKADDR_HV`, `HV_GUID_VSOCK_TEMPLATE` and `HV_PROTOCOL_RAW`. No hand-written FFI was needed.
- What worked on this machine:
  - create, start and properties (`RuntimeId`);
  - hvsock in both directions;
  - a clean guest-initiated power-off, observed with `HcsWaitForComputeSystemExit`;
  - terminate-on-handle-close;
  - dockerd answering through a vsock-to-unix relay.
- The elevated part runs; the unelevated part fails exactly as described in Answer 1.
- The time to a booting VM was under an hour of coding.
- The hard parts of an HCS backend are not the HCS calls. They are listed under 7.

### 3. Guest kernel and image

**Required kernel features** [M] (from the WSL kernel's `/proc/config.gz`):

- Hyper-V: `HYPERV`, `HYPERV_VSOCKETS`, `HYPERV_STORAGE` (storvsc), `HYPERV_NET`, `HYPERV_BALLOON`, `HYPERV_UTILS`, plus `PAGE_REPORTING`.
- Filesystems: `EXT4`, `OVERLAY_FS`, `FUSE_FS` (file server), `SQUASHFS` or `EROFS` (system disk).
- Containers: `CGROUPS` / `MEMCG` / `CGROUP_BPF` / `CPUSETS` / `PIDS`, `USER_NS`, `SECCOMP`.
- Networking: `NF_TABLES`, `NF_NAT`, `BRIDGE` plus `BRIDGE_NETFILTER`, `VETH`, `VXLAN` (Swarm overlay), `TUN` (a netstack TAP in the guest), `IP_NF_IPTABLES` / `NFT_COMPAT` (Docker's iptables-nft).
- Not needed: virtio. HCS offers no virtio devices except through WSL's private device emulator. [S] Hyperbutler ADR 0007.

| Kernel | Pro | Con |
|---|---|---|
| **WSL's kernel** (`6.18.58.1-microsoft-standard-WSL2`) | [M] Boots unchanged under `LinuxKernelDirect`, with every Hyper-V driver, hv_balloon, page reporting, 9p, virtiofs, FUSE, overlay and cgroups built in. Microsoft maintains it. It can be booted **in place** from `Program Files\WSL\tools` without distributing it. | [M] `BRIDGE`, `BRIDGE_NETFILTER`, `IP_NF_IPTABLES`, `NFT_COMPAT`, `TUN`, `IPVLAN` and `MACVLAN` are **modules**. WSL ships them separately, so Docker's default bridge network needs WSL's modules as well. In place, it requires WSL to be installed, which defeats "no WSL", and it changes under us with every WSL update. Shipped, it is GPL-2.0: we must offer the matching source (`microsoft/WSL2-Linux-Kernel` at the tag). |
| **Alpine `linux-virt`, pinned** (Hyperbutler's choice) | [S] The same Alpine release as `distro/` (3.25), signed packages, security updates from Alpine. Hyperbutler loads 5 modules in stage 1 and boots in ≈ 0.33 s of kernel init. | Hyper-V drivers are modules, so stage 1 must load them. We take Alpine's cadence and config. GPL source bundle (aports commit + kernel.org tarball) per release. |
| **Own minimal config** | Smallest, fastest, everything built in, one file. | A kernel CI pipeline, config review on every bump, and security backports are on us forever. |

**Initramfs vs. disk.** [M] With Moby in the initramfs:

- 162 MiB of `Shmem` stays pinned;
- `HcsStartComputeSystem` takes 351 ms instead of about 100 ms;
- guest boot takes 610 ms instead of 220–380 ms.

[S] Hyperbutler measured the same and moved to a small stage-1 initramfs plus a **read-only erofs system disk** plus an **ext4 data disk**. That saved 107 MiB of the idle figure, and their idle VM went from 534 to 304 MiB.

**Reuse of `distro/` (#22).** [I] The recipe stays the source of truth:

- `versions.toml` (Alpine 3.25 minirootfs, the pinned apk closure, Moby 29.10.2) and `rootfs/` overlay.
- Only the output changes: `cargo xtask build-distro` would emit a system disk (erofs or ext4) plus a stage-1 initramfs, instead of, or as well as, the WSL tarball.
- `/etc/wsl.conf` becomes irrelevant.
- `wisp-agent` would be started by the stage-1 init after `switch_root`, or would itself be PID 1. It keeps its ADR-010/012 role: supervise containerd and dockerd, own the cgroup tree and serve vsock.
- Building the image without WSL needs `mkfs.erofs` or `mke2fs`. Hyperbutler runs these in a container on its own engine.
- [I] For Wisp, the simplest route is a build VM booted by the same HCS code. It needs elevation, which is acceptable for a release build and not for contributors on Home.

### 4. Networking without admin

| Option | Admin? | Ports on `localhost` | `host.docker.internal` | DNS / VPN | Effort |
|---|---|---|---|---|---|
| **HCN/HNS NAT** (`computenetwork.dll`) | [S] works for a Hyper-V Administrators member unelevated (Hyperbutler guest-networking.md); [I] needs the group or the broker otherwise | host forwarder needed anyway | gateway IP | [S] no DHCP and no DNS at the gateway; split DNS failed; host-wide vNIC and WinNAT and a /24 that can collide with LAN, VPN, WSL or Docker Desktop. [S] Lima's HCS mode can run one instance at a time because its subnet is fixed. | medium; adds verbs to the broker |
| **User-mode stack on the host over hvsock** (Hyperbutler: gVisor netstack modeled on gvisor-tap-vsock) | **none**: the hvsock service is in the VM document | host listeners in the user process forward over hvsock | a reserved address in the stack's subnet, mapped to host loopback with a policy | [S] DNS answered through the Windows resolver, so NRPT, split DNS and the hosts file apply. Traffic is ordinary sockets of the user's process, so full-tunnel VPNs see normal app traffic. 10.2 Gbit/s host → container after tuning. | high if built; medium as a sidecar |
| **gvisor-tap-vsock `gvproxy` as a sidecar** (Apache-2.0, Go; used by Podman and Rancher) | none | yes (its forwarder API) | yes (its built-in host gateway) | DNS through the host; VPN-friendly. [S] Rancher has seen VPN regressions with it. | medium: a Go binary (≈ 15 MB) to ship, supervise and update; Windows hvsock listener mode must be checked |
| **Rust: `smoltcp` + own TCP/UDP forwarders** | none | yes | yes | yes, if we build the DNS forwarder | high: [I] 8–12 weeks to reach gvproxy's robustness (TCP edge cases, UDP, ICMP, IPv6) |
| **No NIC: per-connection CONNECT relay** (Hyperbutler's first spike) | none | yes | yes | TCP only, no UDP or ICMP; containers expect a real network | low, but only a stopgap |
| WSL's Consommé (`wslc`) | – | – | – | [S] the right design (virtio frames read by a user-level process), but private to WSL | not available |

**[I]** The user-mode stack is the VPN-robust choice on either backend. WSL's NAT and mirrored modes are what #21 is about.

### 5. File sharing

| Mechanism | Speed | inotify for Windows edits | Fits the broker model? |
|---|---|---|---|
| **HCS Plan9 shares** (what WSL's drvfs and LCOW use) | [S] 14–2000× slower than guest ext4, about 2 ms per `stat` through `vmwp` | [S] none, 0 of 80 events | No: shares are in the VM document or added with `HcsModifyComputeSystem`, so the broker would take host paths |
| **virtio-fs** | [S] `wslc` reports virtiofs ≈ 2× Plan9 | [I] no host-side notifications without extra work | Not in the HCS schema. Only WSL's private `FlexibleIov` emulator offers it. |
| **Own FUSE server over hvsock** (Hyperbutler `internal/share`) | [S] cached metadata 1.2× ext4, `git status` 1.7×, reads 1.12×; creates and writes 10–100× ext4 (10k creates 11.5 s vs 0.11 s) | [S] **yes**: host `ReadDirectoryChangesW` → FUSE invalidations and replayed ops; p95 3.4 ms, none missed; Vite and webpack rebuild | Yes: the user process serves it, opening relative to a share-root handle and never following links |
| Mutagen-style sync into ext4 | ext4 speed | yes, but a copy and conflict rules | yes |

[S] The write-up and Hyperbutler's README report a bind-mount `stat` of 2000 files at 0.04 s, against 2.3 s for Docker Desktop on WSL. **[I]** That is where an HCS backend helps users most visibly. Note, though, that the FUSE-over-vsock server is **not HCS-specific**: the WSL kernel has FUSE and `hv_sock` built in [M], so the same server could serve `/mnt/wisp` inside the `wisp` distro and fix #20 and #74 on WSL too.

### 6. Memory and disk

**HCS memory options.**

- [S] Schema reference: `SizeInMB`, `AllowOvercommit`, `EnableHotHint` (2.0), `EnableColdHint` (2.0), `EnableDeferredCommit` (2.1), `EnableColdDiscardHint` (2.2). Contrary to Hyperbutler ADR 0002, these are documented, if thinly.
- [S] Hyperbutler: HCS rejects `EnableColdDiscardHint` without `EnableDeferredCommit` (`0x80070057`).
- [S] Dynamic memory "balancing" (`BalancingEnabled`) stays false. Reclaim comes from guest free page reporting through `hv_balloon`.
- [M] confirmed above, including that it fails without the hints.

**How Hyperbutler reaches about 300 MiB.** [S] idle-memory.md:

- 4 GiB / 8 vCPU guest;
- erofs system disk instead of initramfs: −107 MiB;
- `swiotlb=noforce`: −64 MiB;
- THP `madvise`: −50 MiB;
- binaries pre-read, then 16 KiB readahead: about −40 MiB and a flat line;
- `page_reporting_order=0`;
- capped dentry and inode hash tables above 4 GiB;
- non-PIE dockerd and containerd (v0.3.0);
- a guest page-cache trimmer after 10 s idle.

The result was 304.5 MiB total (engine 14.9, `vmmem` 284, `vmwp` 5.5). The release figure is **319.3 MiB with the broker**: engine 20.5, `vmmem` 286.9, `vmwp` 5.0, broker 6.9 (status.md). [S] They chose not to shrink the guest. At 2 GiB they measured 275 MiB, because `mem_map` costs 16 MiB per GiB.

**Wisp's budget.** [M] The floor of an HCS VM is about 100 MiB at 1 GiB and 143 MiB at 4 GiB, before any userland.

- ADR-012 measured the engine at 130–182 MB in its cgroup.
- **[I]** A Wisp HCS VM of 2 GiB with a system disk should idle at about 230–280 MiB total host memory. That meets ADR-009's ≤ 200 MB for the engine only if we read "engine" as the guest's userland, or trim as aggressively as Hyperbutler did.
- On WSL, ADR-012 measured a `vmmemWSL` delta of 110–135 MB for the engine. That is the delta on top of a VM floor that someone else pays for, or that we pay for when no other distro runs.
- **[I]** For the true "Wisp alone" comparison, the WSL VM's own floor must be added. Measuring it is in #42.

**Disk.** [S] Hyperbutler (ADR 0002, disk-reclaim.md):

- a dynamic VHDX with **1 MiB blocks**, stored as an NTFS sparse file;
- attached on SCSI with `AlwaysAllowSparseFiles` (schema 2.6);
- ext4 in the guest, with periodic and event-driven `fstrim`.
- 1 GiB of deleted files went from 1035 to 11 MiB on the host while the VM ran. With the default 32 MiB blocks, holes under 32 MiB never came back.
- Plain (non-sparse) VHDX returned nothing.
- **When the host disk is full**, the guest gets `EIO` (not `ENOSPC`) and ext4 loses in-flight writes, so a **free-space guard** is required. It is a guest-side reservation, with pausing the VM as the last resort.

**[I]** #35 is a WSL problem only because WSL owns the VHDX format. On HCS we choose it.

### 7. Effort, maintenance, licensing

The estimates are **[I]**: one developer working with an agent, from Hyperbutler's history and this spike.

| Work item, HCS backend only | Estimate | Notes |
|---|---|---|
| `wisp-platform::hcs` VM lifecycle: create, start, stop, terminate, properties, lease, orphan sweep, pause/resume | 1–2 weeks | The prototype covers the happy path. |
| **Broker service:** SYSTEM, about 7 typed verbs, per-user pipes, data dir by handle, image pin, fuzzing, two-account tests | 4–6 weeks + #77 review | Every bug is a local privilege escalation; see the Docker Desktop CVE list below. |
| Installer: per-machine MSI with one UAC prompt, VMP enable plus reboot handling, service install, upgrade and uninstall | 2–3 weeks | Replaces #58's per-user MSI. Broker upgrades need admin again. |
| Guest kernel: pinned Alpine `linux-virt` plus modules, or own build; GPL source bundle per release | 1–3 weeks, then ongoing | Security updates within days. |
| Guest image: stage-1 initramfs + system disk + data-disk format, from the `distro/` recipe | 2–3 weeks | Needs a WSL-free build path. |
| Networking: gvproxy sidecar (ports, DNS, host gateway, IPv6) | 2–4 weeks | A Rust stack instead: 8–12 weeks. |
| File sharing: FUSE-over-hvsock server with inotify replay and path translation | 6–10 weeks | Plan9 instead: about 1 week, but slow and no events. |
| Disk: sparse 1 MiB-block VHDX (virtdisk), `AlwaysAllowSparseFiles`, `fstrim`, free-space guard | 2–3 weeks | Closes #35 and part of #40. |
| Memory: hints, command line, guest cache trim (ADR-012 cgroup reclaim applies unchanged) | about 1 week | |
| HCS compatibility rig: Home and Pro on real hardware (CI runners have no nested Hyper-V) | ongoing | [S] KB 26100.9711 broke an HCS query in October 2026 ([WSL #41917](https://github.com/microsoft/WSL/issues/41917)). |
| **Total** | **about 21–35 weeks**, plus kernel and broker maintenance | |

On WSL2 the remaining M1 work is mostly #24 and #26. #20, #21, #34 and #35 stay as problems to mitigate. The FUSE server and a user-mode network stack would partly address #20 and #21 there too.

**Licensing.**

- **Kernel and BusyBox (GPL-2.0):** ship the complete corresponding source with each release, as an asset next to the binaries. A link to Alpine's or Microsoft's servers is not equivalent access. [S] Hyperbutler ADR 0005 has a worked table.
- **Adapting Hyperbutler code (Apache-2.0):**
  - keep its copyright notices and the LICENSE text;
  - carry the relevant parts of its NOTICE file (§4(d));
  - mark changed files (§4(b)).
  - Its own NOTICE credits gvisor-tap-vsock for the netstack design.
  - Apache-2.0 is compatible with any license #11 picks for Wisp, as MIT, Apache or dual licensed.
- **Shipping `gvproxy`:** Apache-2.0, so its LICENSE and NOTICE must ship too.
- **Moby:** Apache-2.0. Same obligations under ADR-010 already.

### 8. What Wisp would still add over Hyperbutler

**What Hyperbutler already has** [S]:

- the broker;
- the netstack;
- the FUSE file server;
- the sparse disk and free-space guard;
- a Docker Desktop import (`internal/desktopimport`);
- an **on-demand WebView2 GUI** (`hyperbutler gui`, added after the write-up, which still said "no GUI");
- an MCP server;
- an agent sandbox VM;
- opt-in autostart;
- a 24 h soak;
- a 146 MB MSI.

**What it does not have** [S]:

- **No lazy start and no idle shutdown.** Its VM stays running ("n/a (the VM keeps running)" in compare-docker-desktop.md), and the VM's lifetime is the engine process's lease.
- **No tray.** Its tray is "off by default, if offered" (REQ-UX-011).
- No WSL backend and no zero-admin path.
- x64 only.
- No macOS.

**What Wisp would add:**

- **0 MB when idle:** lazy start on the first API call (#36) and idle shutdown (#37). With an HCS boot to dockerd at about 1.6 s [M], the ADR-009 cold-start budget of ≤ 4 s is reachable. **[I]** This is the main measurable difference: about 300 MiB vs 0 MiB for a user who has Docker installed but is not using it.
- A native Slint GUI and a tray icon. Rust throughout, with no Go runtime on the host. Path translation that is compatible with Docker Desktop (#18, #27). A macOS backend from the same traits (#70, #71).
- **A choice of backend:** WSL2 without admin rights or a service, or a dedicated VM with a broker. Hyperbutler cannot offer the first.

**[I]** Without lazy start and idle shutdown, Wisp-on-HCS would be a re-implementation of Hyperbutler in another language. The differentiation rests on the resource lifecycle and the zero-admin WSL path, not on the VM backend.

## Permissions, policy and adoption risks

This section weighs heavily in ADR-013.

### Who can install and run what

| Step | WSL2 distro (`wisp`) | HCS VM |
|---|---|---|
| Enable Virtual Machine Platform | admin + reboot if missing ([S] [WSL install](https://learn.microsoft.com/en-us/windows/wsl/install)) | the same, admin + reboot if missing |
| Install the runtime | WSL from the Store or MSI (admin once, often already done by IT) | nothing more |
| Register Wisp's engine | `wsl --import` / `--install --from-file`, **per user, no admin**: registrations live in HKCU ([S] [WSL registry.cpp](https://github.com/microsoft/WSL/blob/master/src/windows/common/registry.cpp)). [I] No Microsoft page states "no admin" in so many words. | **a Windows service: admin** (standard Windows behaviour), or the user joins Hyper-V Administrators (admin, plus a sign-out) |
| Daily use | no admin ([M] ADR-011) | no admin through the broker; [M] the VM's hvsock works for the user |
| Updates | per-user MSI or files; distro update in place | CLI and image updates per user. **Broker updates need admin.** [S] Hyperbutler ADR 0004 |
| Uninstall | per-user | needs admin for the service |

**[I]** On a corporate laptop where WSL is already deployed and the developer has no local admin, the WSL backend installs and runs, and the HCS backend cannot be installed at all. On a personal machine without WSL, both need one UAC prompt and a reboot.

### How other products solved it [S]

**Docker Desktop.**

- `com.docker.service` runs as **SYSTEM**, manages the Hyper-V backend's VM and the hosts file, and listens on a pipe limited to `docker-users`.
- It is installed only in all-users mode, which needs admin. With the WSL2 backend, "the service isn't necessary".
- Enabling Windows containers lets `docker-users` members become admin.
- Source: [Docker permission requirements](https://docs.docker.com/desktop/setup/install/windows-permission-requirements/).

**Podman.**

- The Hyper-V provider needs an admin terminal. `podman system hyperv-prep` (admin) writes HKLM vsock entries and adds the user to Hyper-V Administrators.
- WSL is the default, and "the only supported option on the Home flavor".
- Podman 6 installs per user.
- Sources: [Podman blog](https://blog.podman.io/2024/06/the-new-hyper-v-option-in-podman-windows-installer/), [hyperv-prep](https://docs.podman.io/en/latest/_sources/markdown/podman-system-hyperv-prep.1.md.txt), [Podman 6 MSI](https://blog.podman.io/2026/07/podman-6-new-dual-purpose-msi-installer-explained/).

**Rancher Desktop.** Requires WSL. Its optional privileged service needs admin; without it, ports bind only on 127.0.0.1 ([docs](https://docs.rancherdesktop.io/getting-started/installation)).

**WSL itself, and `wslc`.**

- `wslservice.exe` is a SYSTEM service.
- For WSL containers (GA 2026-09-29) Microsoft split it: the privileged service creates the VM through HCS and "does not retain ownership", and `wslcsession.exe` "runs on behalf of the calling user". Networking is read by a user-level process ([architecture post](https://devblogs.microsoft.com/commandline/wslc-architecture-deep-dive/)).
- This is Hyperbutler's design, done by Microsoft.

**Multipass 1.17.** HCS is the default driver on all editions ([release notes](https://github.com/canonical/multipass/blob/main/docs/reference/release-notes/1.17.0.md)). Multipass always had a privileged daemon. The service account of its HCS driver was not checked.

**Lima.** The `hcs` mode is experimental and needs Hyper-V Administrators plus an admin shell.

**Windows Sandbox.** Not on Home ([docs](https://learn.microsoft.com/en-us/windows/security/application-security/application-isolation/windows-sandbox/windows-sandbox-overview)).

**[I]** Every product that runs its own VM on Windows has either a privileged service or asks the user to join Hyper-V Administrators. Those that care about no-admin use (Podman, Rancher, Docker Desktop's per-user mode) default to WSL.

### A SYSTEM broker is an attack surface [S]

Docker Desktop's privileged components have a long local-privilege-escalation record:

| CVE | Root cause |
|---|---|
| CVE-2020-11492 | named-pipe squatting |
| CVE-2022-25365 | arbitrary file move |
| CVE-2022-31647 | symlinked `DataFolder` in `hyperv/destroy`, leading to arbitrary delete |
| CVE-2022-37326 | `pidfile` field, leading to arbitrary file create or delete |
| CVE-2022-38730 | link following in `windowscontainers/start` |
| CVE-2024-5652 / ZDI-25-306 | junction following, leading to folder delete and then SYSTEM |
| CVE-2025-3224 | updater file operations on an attacker-created directory |
| CVE-2025-9164 | installer DLL search in Downloads |
| CVE-2025-14740 | bad ACL on `C:\ProgramData\DockerDesktop` |
| CVE-2025-15558 | CLI plugins loaded from `ProgramData` |

Sources: [NVD](https://nvd.nist.gov/vuln/detail/CVE-2020-11492), [Tenable](https://tenable.com/cve/CVE-2022-25365), [CyberArk / Palo Alto](https://www.cyberark.com/resources/threat-research-blog/breaking-docker-named-pipes-systematically-docker-desktop-privilege-escalation-part-2), [ZDI](https://zerodayinitiative.com/advisories/ZDI-25-306), [Docker security announcements](https://docs.docker.com/security/security-announcements/).

The classes are:

- caller-supplied paths combined with link or TOCTOU races;
- pipe squatting;
- installer and updater ACLs.

Hyperbutler's rules (no caller paths, handles only, first-instance pipes, pinned images) target the first two. **[I]** The installer and updater class applies to any per-machine install, including ours. A per-user WSL install of Wisp has none of these classes, because nothing runs above the user.

### Managed and corporate environments

**WSL is a governed surface.** [S]

- Intune and ADMX policies include Allow WSL, Allow Inbox WSL, custom kernel and kernel command line, networking mode, firewall, nested virtualization, and since `wslc`, Allow WSL container, privileged containers and a registry allowlist ([WSL Intune](https://learn.microsoft.com/en-us/windows/wsl/intune)).
- Defender for Endpoint has a WSL plugin, and Windows Firewall rules apply to WSL ([WSL enterprise](https://learn.microsoft.com/en-us/windows/wsl/enterprise)).

**What follows from that.** [I]

- Where IT has disabled WSL, a WSL-based Wisp does not work.
- An HCS VM is not covered by those policies, and the Defender WSL plugin does not see inside it. Some security teams will treat an unmanaged third-party VM plus a SYSTEM service as policy evasion. That is a support and reputation risk for an unknown vendor.
- [S] No Microsoft policy that blocks VMP or HCS for third parties specifically was found.

**AV and EDR.**

- [S] Docker documents AV products that break Hyper-V after Windows updates, and Avast's "exclusive access to Hyper-V" ([troubleshoot](https://docs.docker.com/desktop/troubleshoot-and-support/troubleshoot/topics/)).
- [S] Defender for Endpoint flagged `com.docker.vpnkit.exe` as a VPN.
- No source was found for an EDR flagging `vmcompute` VMs.
- **[I]** A new unsigned SYSTEM service (#56 is still open) plus a VM is the profile that EDR heuristics look at.

**VBS, HVCI and Credential Guard.**

- [S] When these are on, the hypervisor is already running. That is good for both backends: Hyperbutler saw it on Home before any feature was enabled.
- Third-party type-2 hypervisors (VMware, VirtualBox) are the ones that suffer, not HCS.

### Editions, nesting, ARM64 [S]

| | WSL2 | HCS VM |
|---|---|---|
| Windows 11 Home | yes (VMP) | yes (VMP). Hyperbutler and Multipass; [M] VMP-only on Pro |
| Windows 10 | WSL2 on 22H2 | HCS API from 1809. [I] Schema ≤ 2.5 on Windows 10, and `AlwaysAllowSparseFiles` is 2.6 (Win11 21H2). [S] Hyperbutler and Multipass's Home claim target Windows 11. |
| Nested (Hyper-V / Azure VM, Windows 365) | supported in nested Hyper-V; Cloud PCs with 4+ vCPU ([nested](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/nested-virtualization), [W365](https://learn.microsoft.com/en-us/windows-365/enterprise/nested-virtualization)) | [I] the same hypervisor requirement, so the same support. Not tested. |
| ARM64 | supported | **`LinuxKernelDirect` is x64-only**: WSL's own HCS backend throws "HCS Linux direct boot is currently supported only on x64" and uses UEFI boot on ARM64 ([HcsVirtualMachineBackend.cpp](https://github.com/microsoft/WSL/blob/master/src/windows/common/HcsVirtualMachineBackend.cpp)). #67 would need a UEFI boot path. |

### Adoption, documentation and API stability [S]

**hcsshim and LCOW.**

- Docker's LCOW was deprecated in 20.10 and removed in 23.0 "in favor of running Docker natively on Linux in WSL2" ([deprecated](https://docs.docker.com/engine/deprecated/)).
- hcsshim is active (v0.15.0, October 2026) and is building a "V2" LCOW shim for containerd and ACI ([#2667](https://github.com/microsoft/hcsshim/issues/2667)).
- A Microsoft engineer helped a third party wire a NIC into a `LinuxKernelDirect` VM ([#2600](https://github.com/microsoft/hcsshim/issues/2600)).

**Third parties.** Hyperbutler, Multipass (default since 1.17), Lima (experimental), and the stale `hcs-rs` bindings ([rafawo/hcs-rs](https://github.com/rafawo/hcs-rs)).

**Documentation.**

- Learn documents schemas 2.0–2.6, including `LinuxKernelDirect` (2.2), `Plan9`, `HvSocketSystemConfig`, the memory hints and `AlwaysAllowSparseFiles`. Many fields have empty descriptions.
- No Microsoft statement invites or forbids third-party use ([HCS overview](https://learn.microsoft.com/en-us/virtualization/api/hcs/overview)).

**Stability.** HCS behaviour ships with Windows cumulative updates ([WSL #41917](https://github.com/microsoft/WSL/issues/41917)). **[I]** WSL gets Microsoft-side fixes first. A third-party client is just as exposed and nobody's priority.

**WSL investment.** Open source since May 2025 ([blog](https://blogs.windows.com/windowsdeveloper/2025/05/19/the-windows-subsystem-for-linux-is-now-open-source/)), about 30 releases since June 2025, and `wslc` GA in September 2026. There is no official install-base number.

**[I]** WSL is the platform Microsoft is investing in. `wslc` lets IT switch Microsoft's own containers on or off, and Wisp-on-WSL lives inside that governance, while Wisp-on-HCS is outside it.

### UX: install friction and coexistence

**Install.**

- **[I]** HCS route: one UAC prompt for the service, plus VMP if it is missing, and a reboot then. A SmartScreen warning appears until we sign (#56).
- **[I]** WSL route: zero prompts if WSL exists; otherwise WSL's own install with one prompt and a reboot.

**Coexistence.**

- [S] Hyperbutler has not yet run its `bench/coexist`, `bench/noadmin` or `bench/net-vpn` gates.
- [S] It documents silent localhost port shadowing against Docker Desktop (compat.md).
- [M] `hcsdiag list` showed the WSL VM running shortly before the first boot. Whether it was still up during the boots was not checked, so running both VMs at once is not shown here.
- **[I]** Two VMs means two memory floors when the user also runs WSL distros. A user who runs WSL anyway pays nothing extra for Wisp's WSL backend, apart from its own cgroup.

**Isolation.** This is where HCS clearly wins.

- [M] #78 / [memory.md](memory.md): a host commit shortage made the **shared** WSL VM kernel panic. After that, all distro starts failed with `E_UNEXPECTED` until `wsl --shutdown`.
- [M] #22: the WSL VM's root `cgroup.subtree_control` is empty from a fresh distro, so Wisp must enable controllers at the VM-global root, which is shared with the user's distros.
- [M] ADR-012: WSL's `dropCache` reclaim waits for the whole VM to be idle for 2 minutes.
- An HCS VM owns its kernel, its cgroup root, its memory size and its crash domain.
- **[I]** But deferred commit has the same failure mode under host commit pressure: Hyperbutler ADR 0002 lists "HCS may pause or stop the VM" as untested. The difference is that only Wisp's VM dies, not the user's distros.

## Hyperbutler's claims vs. this repo's docs

| Topic | Repo doc says | Hyperbutler / write-up says | Note |
|---|---|---|---|
| Edition | ADR-002 alternatives: HCS VM "needs Hyper-V (Windows Pro)" | Works on Home with VMP only | [M] confirmed with full Hyper-V disabled. **ADR-002's sentence is wrong.** |
| Idle memory | #75 comment: "319 MiB idle with the VM running" | Write-up and compare doc: **322 MiB** (no broker, account in Hyper-V Administrators, 4 GiB / 8 vCPU). README and status.md: **319.3 MiB** (v0.1.0-rc.1 MSI, with broker) | Both are Hyperbutler's numbers, from different builds. Both are total host private WS with the VM **running**. Hyperbutler never stops the VM, so its idle is never 0. |
| Windows 11 Home "works" | #75 comment | Measured on one machine whose account **is in Hyper-V Administrators** (status.md). `bench/noadmin`, `bench/coexist` and the clean-PC MSI install are not run yet. | The broker path for a true standard user is designed and reviewed, but not release-gated. |
| Privileges | #75 comment: "privileged broker Windows service" | Write-up (preview.1): the installer still **added the user to Hyper-V Administrators**. The broker shipped in v0.1.0 (2026-11-04). | Current releases use the broker; `ADDHYPERVADMIN=1` stays as a developer mode. |
| inotify | #75 comment: "working inotify" | The write-up does not mention it. The repo measures p95 3.4 ms with none missed, and writes 10–100× slower than ext4. | Confirmed by the repo docs, not by the write-up. |
| Disk shrinks by itself | #75 comment | 1.5 GiB after deleting about 5 GB, 5 min, no step | Needs a free-space guard ([S] `EIO` on host-full). |
| Undocumented settings | – | ADR 0002: the memory hints and `AlwaysAllowSparseFiles` are "not documented" | [S] They are in Microsoft's schema reference (2.0–2.6). |
| HCS enumeration | ADR-011: `HcsEnumerateComputeSystems` needs admin or Hyper-V Administrators | – | [M] confirmed: `0x8037011B` |
| GUI | – | Write-up: no GUI | The repo now has an on-demand WebView2 GUI (docs/gui.md). |

## WSL2 vs. HCS

| | WSL2 distro (current plan) | Own HCS VM |
|---|---|---|
| Install rights | none when WSL exists; WSL install needs admin + reboot | admin once (service, plus VMP if missing); admin again for broker updates and uninstall |
| Privileged code of our own | none | SYSTEM broker: an LPE surface, needs #77 before release |
| Managed-device fit | WSL Intune / GPO / Defender plugin apply | outside WSL policy; may look like evasion; unsigned service + VM |
| Windows 11 Home | yes | yes ([M] VMP-only; [S] Home) |
| ARM64 (#67) | yes | no `LinuxKernelDirect`; needs UEFI boot |
| Kernel | Microsoft's, shared, updated by WSL | ours: pinned Alpine or own build, GPL source bundle, security updates |
| Isolation | shared VM, cgroup root and crash domain (#78, #22, #34) | own VM, cgroup root, sizing and crash domain |
| "0 MB when stopped" | only when no other distro runs (WSL VM floor) | yes: terminate the VM |
| Boot to dockerd | ADR-009 targets ≤ 1.5 s warm and ≤ 4 s cold (#42 measures) | [M] 1.57 s with an initramfs engine; [S] 1.44 s with Hyperbutler's full start |
| Idle memory, engine running | [M] ADR-012: engine cgroup 130–182 MB, `vmmemWSL` delta 110–135 MB, plus the shared floor | [M] floor 101–143 MiB; [I] about 230–280 MiB total for a 2 GiB engine VM; [S] Hyperbutler 319 MiB at 4 GiB |
| Memory reclaim | free page reporting + our cgroup `memory.reclaim` (ADR-012); WSL's VM-wide gate | free page reporting with our own parameters ([M] 10 s WS, 30 s commit) + the same cgroup reclaim |
| Disk shrink | #35: the WSL VHDX never shrinks on its own; sparse is opt-in | sparse 1 MiB-block VHDX + `fstrim` ([S] 1035 → 11 MiB); free-space guard needed |
| Bind mounts | 9P drvfs: slow, no inotify (#20); fixable with our own FUSE server over vsock [I] | own FUSE server needed anyway; Plan9 is as bad as 9P |
| Networking | WSL NAT or mirrored, with VPN and subnet issues (#21); a user-mode stack is possible [I] | user-mode stack needed (gvproxy or own); HCN NAT needs the group or broker |
| Transport (ADR-011) | hvsock + VM discovery through an undocumented registry key; stdio fallback | hvsock to a `RuntimeId` we own; no discovery, no fallback needed |
| Microsoft dependency | WSL behaviour (an open-source product) | HCS behaviour through cumulative updates; thinly documented fields |
| Competition | `wslc` (no Compose yet) on the same platform | Hyperbutler (feature-rich, Apache-2.0), Multipass |
| Our effort to MVP | remaining M1 items (#23, #24, #26–#31) | the same, plus about 21–35 weeks (table in 7) |

## Open points

- Unelevated Hyper-V Administrators membership was not tested here. Changing the group was out of scope. The answer relies on Hyperbutler's measurement and Lima's docs.
- Not measured here: a data VHDX, `fstrim` and sparse reclaim; Plan9 shares; HCN; gvproxy over hvsock.
- Not measured: a dockerd image with the bridge network. It needs WSL's kernel modules or an Alpine kernel. No container was run.
- Idle memory with a read-only system disk instead of an initramfs is inferred (about 150 MiB for the engine VM), not measured.
- Windows 10 and ARM64 were not tested. The schema version a Windows 10 22H2 `vmcompute` accepts is unverified.
- Coexistence under load (WSL VM + HCS VM + Docker Desktop) and host commit pressure with deferred commit were not tested.
