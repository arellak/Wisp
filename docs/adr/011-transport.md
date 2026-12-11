# ADR-011: Host-to-WSL transport for the Docker API

- Status: Accepted for the WSL2 backend (2026-12-11). The VM backend itself is reopened by #75 (ADR-013); hvsocket/vsock is also the natural transport for an HCS VM.
- Issue: [#17](https://github.com/arellak/Wisp/issues/17)
- Research: [docs/research/transport.md](../research/transport.md)

## Context
wispd serves `\\.\pipe\wisp_engine` (ADR-006) and must forward every connection to `dockerd` inside the `wisp` distro (ADR-002, ADR-010). The hop between Windows and the WSL2 VM decides latency, throughput for image loads, `docker cp` and build contexts, security, and how well the relay survives distro restarts. Hijacked connections (`attach`, `exec`, `Upgrade: tcp`) need working half-close. wispd runs unelevated (ADR-003).

The spike measured three options with Rust prototypes on WSL 3.0.5 / kernel 6.18, using an unelevated token:

| | Hyper-V socket | stdio mux over `wsl.exe` | TCP `127.0.0.1` |
|---|---|---|---|
| `/_ping` keep-alive p50 / p99 | 0.47–0.73 / 0.77–1.10 ms | 0.94–1.53 / 1.27–2.01 ms | 0.48–0.79 / 0.84–1.08 ms |
| `/_ping` new connection p50 / p99 | 1.71–2.12 / 2.65–3.15 ms | 1.22–2.03 / 1.66–2.89 ms | 2.28–3.24 / 3.45–14.5 ms |
| 1 GiB stream read / write | 0.80–1.02 / 0.84–1.26 GB/s | 0.30 / 0.29 GB/s | – |
| Reachable by | the owning user's Windows processes | the wispd process only | any local process, any user, browsers |

dockerd's own floor (client inside the distro) is 0.44–0.46 ms keep-alive.

## Decision
- **Primary: Hyper-V sockets.**
  - `wisp-agent` listens on `AF_VSOCK` (`VMADDR_CID_ANY`, one port chosen per agent start).
  - wispd opens one `AF_HYPERV` socket per client connection to `{VmId, ServiceId = <port>-FACB-11E6-BD58-64006A7986D3}`.
  - No admin rights and no service GUID registration are needed (measured).
  - wispd finds the VM by enumerating `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\HostComputeService\VolatileStore\ComputeSystem` (readable unelevated) and dialing each candidate with a token handshake, like Rancher Desktop does.
  - Every data connection starts with a 37-byte preamble (magic, kind, per-start token). The agent accepts only peers with CID 2 (host).
  - It rediscovers on `WSAEADDRNOTAVAIL` / `WSAETIMEDOUT`, sets `HVSOCKET_CONNECT_TIMEOUT` to 1 s, and copies with buffers of at least 256 KiB.
- **Lifetime and control:** wispd keeps one `wsl.exe -d wisp -u root --exec /usr/local/bin/wisp-agent serve` process (ADR-010). Its stdin/stdout carry the **control channel** in the mux frame format of the research doc. The agent sends a magic hello first, then wispd sends `CONFIG` (token, port, engine settings), and the agent answers `READY`, `HEALTH`, `LOG` and `SHUTDOWN`. wispd restarts a dead anchor lazily, on the next API call, never eagerly, and with a startup deadline.
- **Fallback: stdio mux.** The same frame format carries Docker connections as streams over the anchor's stdio, with per-stream credit flow control (1 MiB window, 64 KiB frames) and pipelined `OPEN`. It is used when VM discovery or hvsocket fails, and the setting `engine.transport = "auto" | "hvsocket" | "stdio"` selects it explicitly.
- **The named pipe** is created in message mode with a current-user DACL, so the Docker CLI's `CloseWrite` (a zero-byte message) reaches the relay as EOF.
- **No TCP**, neither as the endpoint (ADR-006) nor as the internal hop.

## Alternatives considered
- **stdio mux as primary:**
  - It needs no VM GUID, no listener, and has the best new-connection rate under churn (~4000/s against ~1000/s).
  - But `wsl.exe`'s stdio relay caps throughput at ~300 MB/s and doubles keep-alive latency.
  - All streams share one carrier, so we would own flow control and head-of-line behavior.
  - It stays as the fallback.
- **TCP on `127.0.0.1` through WSL localhost forwarding:** it works in NAT mode without setup, but it is unauthenticated, reachable by every local user and by browsers (DNS rebinding and cross-origin requests against the Docker API), and breaks when the user disables `localhostForwarding`. Rejected.
- **`HcsEnumerateComputeSystems` / `hcsdiag` to find the VM:** both need admin or Hyper-V Administrators (measured). Rejected.
- **A Windows-side hvsocket listener, guest dials out:** it needs a service GUID registered under `HKLM\…\GuestCommunicationServices`, which needs admin. Not needed.

## Consequences
- wispd depends on an undocumented registry key to find the VM. If Windows or WSL changes it, `auto` falls back to stdio, and `wisp doctor` (#30) reports which transport is active and why.
- `wisp-agent` (#23) implements the vsock listener, the token check, the control channel and, for the fallback, the stream mux. `wisp-platform`'s `Transport` trait (ADR-007) gets two implementations: `HvSocketTransport` and `StdioMuxTransport`.
- The relay (#26) needs integration tests on a real WSL install (#32):
  - `echo hi | docker run --rm -i alpine cat` (half-close through a message-mode pipe; not verified in the spike)
  - `docker exec -it`
  - a 1 GiB `docker cp`
  - `wsl --terminate wisp` during a stream
  - an unexpected VM restart
  - `[interop] enabled=false` with the stdio carrier (not verified in the spike)
- One `wsl.exe` process (~8–14 MB working set) stays alive while the engine runs. It is the agent's anchor in either transport.
- `docker save`/`load` throughput is limited by dockerd (~25 MB/s save with the containerd image store), not by the transport.

## Related
- Implemented by [#26](https://github.com/arellak/Wisp/issues/26) and [#23](https://github.com/arellak/Wisp/issues/23). Related: [#3](https://github.com/arellak/Wisp/issues/3), [#7](https://github.com/arellak/Wisp/issues/7), [#19](https://github.com/arellak/Wisp/issues/19), [#30](https://github.com/arellak/Wisp/issues/30), [#32](https://github.com/arellak/Wisp/issues/32), [#36](https://github.com/arellak/Wisp/issues/36).
