# Research: host-to-WSL transport for the Docker API (#17)

Status: research spike, 2026-12-11. Feeds ADR-011 ([011-transport.md](../adr/011-transport.md)) and the relay (#26). Related: #3, #7, #19, #23.

## TL;DR

| | Hyper-V socket (hvsock ⇄ AF_VSOCK) | stdio mux over `wsl.exe` | dockerd on `127.0.0.1` TCP |
|---|---|---|---|
| Works unelevated | **yes** (measured) | **yes** (measured) | yes (measured) |
| `GET /_ping` p50 / p99, keep-alive | **0.47–0.73 / 0.77–1.10 ms** | 0.94–1.53 / 1.27–2.01 ms | 0.48–0.79 / 0.84–1.08 ms |
| `GET /_ping` p50 / p99, new connection each | 1.71–2.12 / 2.65–3.15 ms | **1.22–2.03 / 1.66–2.89 ms** | 2.28–3.24 / 3.45–14.5 ms |
| 1 GiB raw stream, read / write | **0.80–1.02 / 0.84–1.26 GB/s** | 0.30–0.32 / 0.28–0.29 GB/s | not measured |
| 50 parallel connections | 0 errors | 0 errors | 0 errors |
| Who can connect | Windows processes of the user that owns the WSL VM; nothing inside the VM | only the process holding the `wsl.exe` pipes | **every local process, every user, browsers** |
| Extra moving parts | VM GUID discovery (undocumented registry key) | own framing + flow control | none, but localhost forwarding must be on |

**Recommendation:** Primary transport is **Hyper-V sockets**: wispd dials an `AF_VSOCK` listener of `wisp-agent` inside the VM, one hvsocket per client connection. The **fallback** is the **stdio mux** over the `wsl.exe … wisp-agent serve` process that wispd keeps running anyway. That process carries the control channel in the same frame format from day one, so the fallback is cheap to add. **TCP is rejected** (ADR-006 already forbids it; numbers below are only a baseline).

`docker save`/`docker load` of a 1 GB image are limited by dockerd (22–29 MB/s save, 40–108 MB/s load) on every transport, including a client inside the distro. The transport choice does not change them.

## Method

- **Machine:** Windows 11 Pro 10.0.26300, 12 logical CPUs, 32 GB RAM. WSL 3.0.5, kernel 6.18.58.1-microsoft-standard-WSL2, NAT networking (no `.wslconfig`). The machine was shared with other agents running their own test distros and builds, so numbers are noisy. Every latency row is 3 runs × 1000 requests, and the table shows the range of the per-run values.
- **Test distro:** `wisp-test-transport`, imported from `alpine-minirootfs-3.25.0-x86_64.tar.gz` (SHA256 `2ca566ad…bab568`, checked against the published `.sha256`). It ran the upstream static Moby 29.10.2 binaries (`docker-29.10.2.tgz`, SHA256 `6813af07…5501d9`). Download.docker.com publishes no checksum for the static tarballs, so this hash is only the one we computed. dockerd listened on `unix:///var/run/docker.sock` and, for the baseline only, on `tcp://127.0.0.1:2375`.
- **Elevation:** the shell running the experiments was elevated (`net session` succeeds). Every Windows-side relay and probe was therefore started with `runas /trustlevel:0x20000`. That gives a medium-integrity token with `BUILTIN\Administrators` as deny-only, which is the same as a normal unelevated process. The benchmark clients only open named pipes, and their elevation does not matter for the transport.
- **Prototypes** (throwaway, not committed; they lived in `.cache/research-transport/proto`). They are a Rust crate on tokio with three binaries:
  - `agent` (Linux, built in the distro): `agent vsock <base>` listens on vsock ports base+0 (→ docker.sock), base+1 (source: sends 1 GiB of zeros) and base+2 (sink: reads N bytes and answers `OK`). `agent stdio` serves the same targets over the mux protocol on stdin/stdout.
  - `relay` (Windows): serves `\\.\pipe\<name>`, `<name>_src` and `<name>_sink`. Each pipe connection is forwarded through either an hvsocket (`relay hv auto <name>`) or the mux over one long-lived `wsl.exe -d <distro> -u root --exec /usr/local/bin/wtp-agent stdio` (`relay mux …`). It is the shape #26 will have, minus HTTP awareness.
  - `bench`: a synchronous HTTP/1.1 client that connects to `npipe:`, `tcp:` or `unix:`. Modes: `ping-new` (new connection per request), `ping-ka` (one keep-alive connection), `par-new`/`par-ka` (50 threads), `raw-read`/`raw-write` (1 GiB), `get`/`post` (image save/load), and `watch` (polls every 100 ms and prints state changes).
- **Baselines:** the same `bench` binary inside the distro against `docker.sock` (dockerd's own cost), and `relay hvbench` (raw hvsocket from Windows without a pipe or tokio).

## Measured numbers

### Latency, `GET /_ping` (ms, 1000 requests per run, ranges over 3 runs)

| Path | new conn p50 | new conn p99 | keep-alive p50 | keep-alive p99 |
|---|---|---|---|---|
| In-distro client → docker.sock (dockerd floor) | 0.59–0.62 | 0.94–1.03 | 0.44–0.46 | 0.72–0.93 |
| Raw hvsocket from Windows, no pipe (`hvbench`) | connect only: 0.61–0.74 (p99 1.4–1.7) | | 0.38–0.50 | 0.62–0.76 |
| **pipe → relay → hvsocket → agent → docker.sock** | 1.71–2.12 | 2.65–3.15 | 0.47–0.73 | 0.77–1.10 |
| **pipe → relay → mux → wsl.exe stdio → agent → docker.sock** | 1.22–2.03 | 1.66–2.89 | 0.94–1.53 | 1.27–2.01 |
| TCP 127.0.0.1:2375 via WSL localhost forwarding (no relay) | 2.28–3.24 | 3.45–14.5 | 0.48–0.79 | 0.84–1.08 |

What the numbers mean:
- hvsocket adds almost nothing per request on an open connection: keep-alive is within ~0.1–0.3 ms of dockerd's own floor.
- A new hvsocket connection costs ~0.7 ms, plus a thread hop because the prototype connects in `spawn_blocking`. The mux has no per-connection handshake because `OPEN` is pipelined with the first `DATA`, so it is cheaper for one-request connections.
- The mux keep-alive round trip is ~0.5–0.8 ms slower than hvsocket. That cost is in `wsl.exe`'s own stdio relay (Windows pipe → wsl.exe → hvsocket → WSL init relay → Linux pipe → agent, and back).
- The Docker CLI and Compose keep connections alive, so keep-alive latency is the one that counts most.

### 50 parallel connections (0 errors on every transport, 2 runs)

| Path | 50 × 20 pings, new connection each | 50 × 100 pings, keep-alive |
|---|---|---|
| In-distro client → docker.sock | 3053 req/s, p50 9.7 ms, p99 70 ms | 5043 req/s, p50 7.7 ms (client competes with dockerd for VM CPU) |
| hvsocket relay | 857–1130 req/s, p50 39–58 ms, p99 69–107 ms | **12.8k req/s**, p50 2.6 ms, p99 11.6–12.5 ms |
| mux relay | **3730–4074 req/s**, p50 9–10 ms, p99 36–42 ms | 7.8–8.6k req/s, p50 4.7 ms, p99 19–34 ms |
| TCP localhost | 1053–1069 req/s, p50 44 ms, p99 61–65 ms | 8.7–10.5k req/s, p50 2.1–2.3 ms, p99 18–20 ms |

Connection setup across the VM boundary is limited to roughly 1000 new connections/s, both for hvsocket and for WSL's localhost forwarding (which uses hvsockets internally). The mux avoids that limit because it only creates a stream ID. On established connections, hvsocket scales best. 1000 new connections/s is far above what Docker clients do in practice.

### Throughput, 1 GiB (MB/s)

| Path | read (VM → Windows) | write (Windows → VM) |
|---|---|---|
| Raw hvsocket, no pipe, 8 KiB – 1 MiB buffers | 966–1159 | 875–1478 |
| hvsocket relay, tokio `copy_bidirectional` default 8 KiB buffers | 279–352 | 602–647 |
| **hvsocket relay, 256 KiB copy buffers** | **801–1020** | **835–1257** |
| mux relay (64 KiB frames, 1 MiB window per stream) | 299–320 | 283–289 |
| Raw `wsl.exe` stdio, `dd bs=1M` (Python reader/writer) | 191–196 | 513–614 |
| Raw `wsl.exe` stdio, `head -c` (small writes) | 104–106 | — |

The mux is capped by `wsl.exe`'s stdio relay, not by our framing: raw `wsl.exe` stdout alone does not get much past 200–300 MB/s. The 8 KiB default buffer of `tokio::io::copy_bidirectional` costs a factor of 3 on the hvsocket path.

### `docker save` / `docker load` of a 1 GB image (engine-bound)

The image was built with `docker import` from 1 GiB of `/dev/urandom` (incompressible).

| Path | `GET /images/…/get` (save) | `POST /images/load` |
|---|---|---|
| In-distro client → docker.sock | 22–24 MB/s | 70–108 MB/s |
| hvsocket relay | 22–24 MB/s | 68–80 MB/s |
| mux relay | 27–29 MB/s | 64 MB/s (one run 19 MB/s, overlapping a VM disruption, see below) |
| TCP localhost | 22 MB/s | 40–72 MB/s |

dockerd 29 uses the containerd image store by default, and `docker save` from it ran at ~25 MB/s even with the client inside the distro. These benchmarks therefore cannot tell the transports apart. The raw numbers above are what limits `docker cp`, build contexts and `docker load` once dockerd is faster.

## Findings per question

### 1. Hyper-V sockets / AF_VSOCK

- **A user-mode, unelevated Windows process can connect to an `AF_VSOCK` listener in the WSL2 VM.** Measured with a medium-integrity token: `socket(AF_HYPERV=34, SOCK_STREAM, HV_PROTOCOL_RAW=1)` and `connect` to `SOCKADDR_HV{VmId=<WSL VM>, ServiceId=<port GUID>}` work.
- **No service GUID registration is needed** for host → guest connections. `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Virtualization\GuestCommunicationServices` has no vsock entries on this machine, and connects to arbitrary ports (50000–50002) still worked. Registration (admin) is only needed when the *host* listens and the guest dials out, which we do not need. The service ID for vsock port `P` is the template GUID `{P:08X}-FACB-11E6-BD58-64006A7986D3`.
- **Finding the VM GUID:**
  - `HcsEnumerateComputeSystems` (computecore.dll) and `hcsdiag list` fail unelevated ("Insufficient privileges. Only administrators or users that are members of the Hyper-V Administrators user group …", operation result `0x8037011B`). Measured. Elevated, they return `{"Id":"…","SystemType":"VirtualMachine","Owner":"WSL",…}`.
  - `wsl.exe` has no command that prints it (`--status`, `--help` checked).
  - **The registry key `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\HostComputeService\VolatileStore\ComputeSystem` is readable unelevated.** It has one subkey per running compute system, named by its GUID (value `ComputeSystemType=2` for VMs). Reading it took ~0.1 ms. It lists all compute systems on the machine, not only ours, so wispd must dial each candidate and confirm with a handshake. This is exactly what Rancher Desktop does (`probeVMGUID` in `src/go/wsl-helper/pkg/dockerproxy/platform/hyperv.go`, `GetVMGUID` in `src/go/networking/pkg/vsock/handshake_windows.go`). The key is undocumented, so treat it as a risk. That is one reason to keep the stdio fallback.
  - The elevated and the unelevated `wsl.exe` used the **same** VM (same `/proc/sys/kernel/random/boot_id`).
- **Failure modes (measured):**
  - When the VM is gone (stale GUID), `connect` fails at once with `WSAEADDRNOTAVAIL` (10049). Rediscovery took 2.2 ms, and the relay recovered without help after a VM restart.
  - When the VM is alive but nothing listens on the port (distro stopped, agent not yet up), there is **no reset**: `connect` blocks until `HVSOCKET_CONNECT_TIMEOUT` and then fails with `WSAETIMEDOUT` (10060). Always set the timeout: `setsockopt(level=HV_PROTOCOL_RAW (1), optname=HVSOCKET_CONNECT_TIMEOUT (1), u32 ms)`. Rancher wraps its dial in a 1 s timer for the same reason.
- **tokio works with AF_HYPERV sockets** (measured). Create and connect the socket with `windows-sys`, wrap it with `std::net::TcpStream::from_raw_socket`, then `set_nonblocking(true)` and `tokio::net::TcpStream::from_std`. Reads, writes, `shutdown(Write)` and `copy_bidirectional` work. Do not call `peer_addr`/`local_addr` (the address family is not IP).
- **Peer identity:** connections from Windows arrive at the agent with peer `cid=2` (`VMADDR_CID_HOST`), measured.

### 2. stdio multiplexing

- One `wsl.exe -d <distro> -u root --exec <agent> stdio` carried all streams. 1000-request runs and 50 parallel streams had 0 errors.
- **Throughput is the weak point:** ~300 MB/s in both directions, capped by `wsl.exe`'s stdio relay (raw `wsl.exe` stdout without our framing reached only ~200 MB/s). Keep-alive latency is ~2× hvsocket's.
- **Latency for new connections is good** (1.2–2.0 ms), and new-connection throughput under 50-way churn is the best of all options (~4000/s). A stream open is one frame, with no handshake.
- **Robustness when `wsl.exe` dies** (measured, partly unplanned, see "Incidents" below):
  - The relay sees EOF on the child's stdout at once. Every open stream is reset, and the client sees the pipe close.
  - **Respawning `wsl.exe -d <distro>` starts the distro again.** After an unplanned VM restart, the relay respawned the carrier, which booted a new VM and the distro (two respawns failed within 80–185 ms with exit code −1, and the third worked ~2 s after the crash). wispd must therefore not respawn eagerly after an intended stop or an idle shutdown.
  - A respawn issued while `wsl --terminate` was still tearing the distro down **hung for 25 s** before exiting with −1. Later respawns failed in ~2 s with `Wsl/Service/CreateInstance/E_UNEXPECTED`. A carrier needs a startup deadline (expect a hello frame within a few seconds or kill it).
  - **`wsl.exe` prints its own errors on stdout**, not stderr (UTF-16LE, e.g. "There is no distribution with the supplied name. Error code: Wsl/Service/WSL_E_DISTRO_NOT_FOUND"). Measured with `2>/dev/null` and `>/dev/null`. The mux reader must therefore expect a magic hello first and treat anything else as a carrier failure, logging it decoded as UTF-16. Warnings such as `wsl: Failed to translate '…'` (seen while `appendWindowsPath` was on) go to stderr.
- `wsl.exe` costs ~8–14 MB working set per process on Windows (measured from `tasklist`). wispd needs one such process anyway, as the agent's lifetime anchor (ADR-010).

### 3. localhost TCP

- **NAT mode (measured):** `dockerd -H tcp://127.0.0.1:2375` in the distro was reachable from Windows at `127.0.0.1:2375` through WSL's localhost forwarding, with no setup. Latency is like hvsocket on keep-alive and worst on new connections (p99 up to 14 ms).
- **Mirrored mode (not measured):** changing `.wslconfig` needs the owner's consent and a VM restart, and both were out of scope. In mirrored mode, Linux and Windows share loopback, so the listener is reachable at `127.0.0.1` as well. If dockerd ever bound a non-loopback address, it could become reachable from the LAN, subject to the Hyper-V firewall.
- **Security:**
  - No authentication. Any local process can connect: other Windows users and sessions (RDP, fast user switching), services, and sandboxed tools that may open loopback sockets.
  - The Docker API is root-equivalent: a privileged container or a bind mount of `/mnt/c` exposes the VM and the user's files.
  - Browsers can reach `http://127.0.0.1:2375` from web pages. Simple cross-origin requests and DNS rebinding are known attacks on exposed Docker APIs, and Private Network Access only partly mitigates them.
  - Localhost forwarding can also be turned off by the user (`localhostForwarding=false`), so it is fragile as well as unsafe.
- Conclusion: baseline only. ADR-006 already rules out TCP for the endpoint, and the same reasoning applies to the internal hop.

### 4. Prior art

- **Rancher Desktop** (`rancher-sandbox/rancher-desktop`, read via the GitHub API):
  - `wsl-helper docker-proxy` serves `npipe:////./pipe/docker_engine` on Windows and dials vsock port `23752375` in the WSL VM (`defaults.go`).
  - The VM is found by enumerating the `HostComputeService\VolatileStore\ComputeSystem` registry key and dialing every GUID in parallel (`hyperv.go`). Its newer networking code adds a signature handshake on a dedicated port so it does not pick another VM (`handshake_windows.go`).
  - The dial has a 1 s timeout, because "normally dial times out after 30 seconds".
  - The pipe is created with `winio.PipeConfig{MessageMode: true}` "to support Docker's half-close semantics": a zero-byte message write from the client (`CloseWrite`) reaches the server as EOF (`serve_windows.go`).
  - Its `vtunnel`/`host-switch` use AF_VSOCK in the other direction (guest → host) and need a privileged service on the host for that.
- **Docker Desktop:** the WSL 2 backend announcement says Docker built "a proxy that exposes Unix sockets as Windows named pipes, using Hyper-V Sockets under the hood". The exact chain (process, port) is not public.
- **npiperelay / wsl-vpnkit / socat-style bridges:** these run a Windows `.exe` *from inside* Linux through WSL interop and pipe bytes over its stdio. That is the same idea as option 2, but in the reverse direction, and it needs `[interop] enabled=true`, which ADR-010 turns off. Option 2 as tested does not need interop: wispd starts `wsl.exe` from Windows. (The carrier was spawned with the default `interop=true`. A run with `interop=false` was prepared but blocked by the incident below. Interop only controls Linux → Windows process launch, so we expect no change, but this is not verified.)

## Security analysis

| Who could reach dockerd | hvsocket | stdio mux | TCP |
|---|---|---|---|
| Same Windows user, any process (medium IL) | yes (measured) | only if it can open the wsl.exe pipe handles of wispd; but it can run `wsl -d wisp -u root` anyway | yes |
| Other Windows users on the machine | expected **no**: the WSL VM is per user, and its hvsocket access follows the VM's security descriptor (**not measured**, no second account) | no | **yes** |
| Web pages in a browser | no (browsers cannot open AF_HYPERV) | no | **yes** |
| Processes in other WSL distros / containers in the same VM | **no**: connecting to `AF_VSOCK` CID 0, 1, 3 or ANY from inside the VM failed with "Network unreachable" (measured; hv_sock only connects guest ↔ host, and there is no `vsock_loopback`). Containers are also blocked by Docker's default seccomp profile, which denies `socket(AF_VSOCK)` | no | yes, through the distro's loopback in NAT mode for that distro only; in mirrored mode, all of them |

The trust boundary in every option is "the Windows user who owns the VM". That user can already run `wsl -d wisp -u root`. hvsocket and mux do not widen it. TCP does.

Two hvsocket-specific risks remain, and both are cheap to close:
1. **Port squatting.** Any root process in *another* distro of the same user shares the VM and can bind the same vsock port before the agent does. wispd would then talk to an impostor. Mitigation: wispd generates a random 32-byte token per agent start and sends it over the stdio control channel. The agent must prove it knows the token in the discovery handshake, and data connections must present it.
2. **Wrong VM.** The registry key lists every compute system on the machine (other users' WSL VMs, Windows Sandbox, Hyper-V VMs). The token handshake also covers this.

The agent additionally rejects any vsock peer whose CID is not `2` (host).

## Recommendation

- **Primary: Hyper-V sockets.** It is the fastest path (≈1 GB/s, keep-alive latency within 0.1–0.3 ms of dockerd's floor). Every Docker connection is an independent kernel socket, so there is no head-of-line blocking, no user-space flow control, and native half-close. It is reachable only from the owning user's Windows processes. It needs no admin and no registration, and both Rancher Desktop and Docker Desktop ship the same approach.
- **Fallback: the stdio mux** over the agent's `wsl.exe` process. It needs no VM GUID and no listener, and works wherever `wsl.exe` works. Use it when discovery fails (the registry key disappears in a future Windows or WSL, or hvsocket is blocked by policy), and expose it as a config switch (`engine.transport = "auto" | "hvsocket" | "stdio"`).
- **Rejected:** TCP on localhost.

## Implementation notes for the relay (#26) and the agent (#23)

### Process and lifetime

1. wispd starts the anchor: `wsl.exe -d wisp -u root --exec /usr/local/bin/wisp-agent serve`, with `stdin`/`stdout` piped and `stderr` captured to the log.
2. The first thing on stdout must be the agent's hello frame (see the frame format). Anything else, or nothing within 10 s, is a startup failure. Kill the child and decode the bytes as UTF-16LE for the error message, because `wsl.exe` writes its errors there.
3. wispd sends `CONFIG` on the control stream: the token (32 random bytes), the vsock port (pick one per start, e.g. random in 0x10000000–0x7FFFFFFF, to avoid collisions) and the dockerd settings. The agent binds the vsock listener, starts containerd and dockerd, and sends `READY` once `/_ping` answers on `docker.sock`.
4. wispd discovers the VM GUID (below) and caches it with the agent's boot ID.
5. **Stop:** wispd sends `SHUTDOWN` (or closes stdin). The agent stops dockerd and containerd gracefully and exits. Then wispd runs `wsl --terminate wisp` if the idle policy says so.
6. **Anchor dies unexpectedly:** mark the engine stopped and fail in-flight connections. **Do not respawn eagerly**, because respawning boots the distro again. Restart lazily on the next API call (#36), with exponential backoff (250 ms → 5 s). Treat a respawn that hangs without a hello as failed after 10 s (a 25 s hang was observed when respawning during a terminate).

### Locating the VM (hvsocket)

```text
candidates = RegOpenKeyEx(HKLM, "SOFTWARE\Microsoft\Windows NT\CurrentVersion\HostComputeService\VolatileStore\ComputeSystem")
             .subkeys()                      # GUID strings, readable unelevated
for each candidate, in parallel (500 ms connect timeout):
    s = hv_connect(candidate, port)
    send  HELLO{magic "WSPH", version 1, kind 'H', token}
    recv  HELLO_ACK{magic "WSPH", version, agent boot_id, agent version}   # 1 s read timeout
first valid answer wins; close the rest
```

- Rediscover when a data connect fails with `WSAEADDRNOTAVAIL` (10049, VM gone) or `WSAETIMEDOUT` (10060, nothing listening), when the anchor restarts, or when `boot_id` changes. Retry the failed client connection once after rediscovery.
- Do not use `HcsEnumerateComputeSystems` or `hcsdiag`: both need admin or Hyper-V Administrators.

### Data connections (hvsocket)

- Host: create the socket with `WSASocketW(AF_HYPERV=34, SOCK_STREAM, HV_PROTOCOL_RAW=1, NULL, 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT)`. Set `HVSOCKET_CONNECT_TIMEOUT` (1 s), connect `SOCKADDR_HV{Family=34, Reserved=0, VmId, ServiceId}`, then wrap the socket into `tokio::net::TcpStream` as described above. A blocking connect on `spawn_blocking` costs ~0.7 ms (measured). Overlapped `ConnectEx` is an optimization for later.
- Preamble: the host sends `magic "WSPD", kind 'D', token` (37 bytes) and immediately the client's bytes, with no wait for an answer. The agent reads the 37 bytes with a 2 s timeout and checks the token in constant time. On failure it closes the connection. Otherwise it connects `/var/run/docker.sock` and splices both ways (copy buffers ≥ 256 KiB, or `splice(2)`).
- Agent: `VsockListener` (`tokio-vsock` 0.7 worked) on `VMADDR_CID_ANY:<port>`. Reject peers whose `cid != 2`.
- **Use ≥ 256 KiB copy buffers** (`copy_bidirectional_with_sizes`). The 8 KiB default cut throughput to ~300 MB/s.
- Half-close: forward EOF as `shutdown(Write)` in both directions. Hijacked endpoints (`attach`, `exec`, `Upgrade: tcp`) depend on it.

### Named pipe side (applies to every transport)

- Create `\\.\pipe\wisp_engine` with a DACL for the current user only (ADR-006). Create the next instance before handing the connected one to a task. The prototype pattern with `tokio::net::windows::named_pipe::ServerOptions` and `first_pipe_instance(true)` worked.
- **Create the pipe in message mode** (`PipeMode::Message`), like Rancher Desktop and dockerd on Windows. The Docker CLI's `CloseWrite` on an npipe is a zero-byte message write, and a byte-mode pipe cannot deliver it. As a result, `docker run -i` / `docker exec -i` with stdin EOF would hang. This comes from Rancher's code comment and go-winio's design. **It was not verified here**, because the hijack test was blocked by the incident below. #26 must include `echo hi | docker run --rm -i alpine cat` as an integration test, in both pipe modes.
- The pipe has no half-close of its own in the other direction. When the remote sends EOF, keep reading from the client until it closes its handle.

### Mux frame format (control channel now, fallback data transport later)

All integers are big-endian.

```text
carrier start: agent → host  "WISPMUX\x01"  (8 bytes)  then frames
               host  → agent "WISPMUX\x01"  (8 bytes)  then frames

frame = stream_id: u32 | kind: u8 | len: u32 | payload[len]      (9-byte header)

stream 0 is the control stream (JSON payloads: CONFIG, READY, HEALTH, LOG, SHUTDOWN, ...)
kinds:
  1 OPEN    host → agent   payload = target name ("docker"), new stream_id (odd, increasing, never reused per carrier)
  2 DATA    both           payload ≤ 64 KiB
  3 FIN     both           sender will send no more DATA (half-close)
  4 RST     both           abort the stream; payload = u32 error code + optional UTF-8 reason
  5 WINDOW  both           payload = u32 credit increment
  6 PING    both           payload = u64 nonce
  7 PONG    both           payload = the same u64 nonce
```

- **Pipelined open:** the host sends `OPEN` and then `DATA` at once. The agent registers the stream on `OPEN`, queues `DATA` while it connects `docker.sock`, and answers `RST` if the connect fails. This avoids the per-connection round trip and is why mux new-connection latency beat hvsocket.
- **Flow control is required:** without it, one slow consumer (a paused `docker logs -f`) either blocks every stream or grows memory without bound. Each side starts with a 1 MiB send credit per stream. The sender may only send `DATA` while it has credit. The receiver sends `WINDOW(n)` after it has written `n` bytes to its local socket. In the prototype this was a `tokio::sync::Semaphore` per stream: `acquire_many(n).forget()` before sending and `add_permits(n)` on `WINDOW`. Receive queues stay bounded by the window.
- **Stream end:** a stream is done when both sides have sent `FIN`, or either side sent `RST`. Ignore frames for unknown stream IDs, except `DATA`, which gets an `RST`.
- **Writer:** one task owns the carrier's write half. It drains a bounded channel (256 frames), uses a 256 KiB `BufWriter` and flushes only when the channel is empty. This batches small frames into few `wsl.exe` writes.
- **Liveness:** `PING` every 10 s on stream 0. If there is no `PONG` within 5 s, kill the carrier.
- **Carrier death:** reset every stream, and do not reconnect streams transparently (HTTP clients retry by themselves).

### Prototype snippets worth keeping

hvsocket connect on Windows (`windows-sys` 0.59):

```rust
#[repr(C)]
struct SockaddrHv { family: u16, reserved: u16, vm_id: GUID, service_id: GUID }

fn port_guid(port: u32) -> GUID {
    GUID::from_u128(0x0000_0000_facb_11e6_bd58_6400_6a79_86d3u128 | ((port as u128) << 96))
}

let s = WSASocketW(34, SOCK_STREAM, 1, null(), 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT);
setsockopt(s, 1, 1, &timeout_ms as *const u32 as *const u8, 4);
let addr = SockaddrHv { family: 34, reserved: 0, vm_id, service_id: port_guid(port) };
WinSock::connect(s, &addr as *const _ as *const SOCKADDR, size_of::<SockaddrHv>() as i32);
let std = std::net::TcpStream::from_raw_socket(s as RawSocket);
std.set_nonblocking(true)?;
let stream = tokio::net::TcpStream::from_std(std)?;
```

Agent listener (`tokio-vsock` 0.7):

```rust
let l = VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, port))?;
let (s, peer) = l.accept().await?;   // peer.cid() == 2 for connections from Windows
```

## Incidents during the spike, and what is still unverified

- About 19 minutes into the benchmarks, the shared WSL VM restarted unexpectedly (new VM GUID `DA06B9D2…`, while another agent's `wisp-test-memory` distro was in the same VM). The cause is unknown. It killed dockerd and the vsock agent in our distro, and it is the "VM restart" data point above: the hvsocket relay recovered through rediscovery, and the mux relay through respawn. It probably also caused the outlier mux `docker load` run.
- After the planned `wsl --terminate wisp-test-transport`, the distro could no longer start (`Wsl/Service/CreateInstance/E_UNEXPECTED`), also from an elevated shell. Importing a fresh second test distro timed out (`Wsl/Service/RegisterDistro/WSAETIMEDOUT`). The other distro in the VM kept running. We could not run `wsl --shutdown` (not allowed on the owner's machine), so the following were **not completed**:
  - the hijack/half-close test with the Docker CLI 29.10.2 for Windows over byte- versus message-mode pipes
  - the `[interop] enabled=false` check for the stdio carrier
  - the "kill only the anchor `wsl.exe`" check (does the agent survive?)
  - a clean distro-restart timing for both relays

  All of these belong in the #26/#32 integration tests.
- Not measured at all: other Windows users' access to the VM's hvsockets, mirrored networking, and memory and CPU cost of the relay under load (the prototype relay used ~6 MB working set when idle).

## Sources

- Rancher Desktop source, read on 2026-12-11 via the GitHub API: `src/go/wsl-helper/pkg/dockerproxy/platform/hyperv.go`, `serve_windows.go`, `defaults.go`; `src/go/networking/pkg/vsock/handshake_windows.go`.
- Docker blog, "Introducing the Docker Desktop WSL 2 Backend": https://docker.com/blog/new-docker-desktop-wsl2-backend
- Docker docs, seccomp (AF_VSOCK blocked in the default profile): https://docs.docker.com/engine/security/seccomp/
- Microsoft docs, "Make your own integration services" (hvsocket, service GUIDs): https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/make-integration-service
