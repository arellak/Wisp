# Agent protocol

wispd talks to `wisp-agent` inside the engine VM over one **carrier** ([ADR-011](adr/011-transport.md)). On WSL the carrier is the stdin/stdout of `wsl.exe -d wisp -u root --exec /usr/local/bin/wisp-agent serve`. Under an own VM ([ADR-013](adr/013-vm-backend.md)) it is one `AF_VSOCK` connection (`wisp-agent serve --control vsock:<port> --control-secret <source>`, see [vsock control channel](#vsock-control-channel)). Docker API traffic normally goes over separate vsock connections; the carrier carries it only in the stdio fallback.

The types live in the `wisp-agent-proto` crate. It is sans-I/O (serde, serde_json and sha2 only) and builds for Windows and Linux musl. This document describes the wire format.

## Carrier

1. The agent writes the 8-byte magic `WISPMUX\x01`, then the `hello` control message.
2. wispd checks the magic. Anything else is a carrier failure: `wsl.exe` writes its own errors to stdout, UTF-16LE encoded, so log those bytes decoded. wispd gives up when the hello does not arrive within 10 s.
3. wispd writes the same magic, then `config`.
4. The agent prepares cgroups, renders `daemon.json`, starts containerd and dockerd, binds the vsock listener and sends `ready` (or `start_failed`).

### Frames

All integers are big-endian.

```text
frame = stream_id: u32 | kind: u8 | len: u32 | payload[len]      (9-byte header)
```

| kind | name | direction | payload |
|---|---|---|---|
| 1 | `OPEN` | host → agent | target name, `docker` |
| 2 | `DATA` | both | bytes; on stream 0 exactly one JSON control message |
| 3 | `FIN` | both | empty; the sender sends no more `DATA` (half-close) |
| 4 | `RST` | both | `u32` reset code + optional UTF-8 reason |
| 5 | `WINDOW` | both | `u32` credit increment |
| 6 | `PING` | both | `u64` nonce, stream 0 |
| 7 | `PONG` | both | the nonce of the `PING` |

- Payloads are at most 1 MiB (`MAX_PAYLOAD_LEN`); `DATA` on a Docker stream at most 64 KiB (`MAX_DATA_LEN`). `FIN` has no payload, `WINDOW` 4 bytes, `PING`/`PONG` 8 bytes. A larger length is a protocol error and the receiver drops the carrier.
- Reset codes: 1 aborted, 2 connect failed, 3 unknown target, 4 unknown stream, 5 flow control, 6 protocol.
- `FrameDecoder` decodes incrementally; `Frame::control` / `Frame::decode_control` wrap control messages.

### Docker streams (stdio fallback)

- The host picks odd, increasing stream ids and never reuses one on a carrier. It sends `OPEN` and may send `DATA` at once (pipelined open). The agent queues that data while it connects `/var/run/docker.sock` and answers `RST connect_failed` if that fails.
- Each side starts with 1 MiB of send credit per stream (`INITIAL_WINDOW`). It sends `DATA` only within its credit. The receiver returns credit with `WINDOW(n)` after it has written `n` bytes to its local socket.
- A stream ends when both sides sent `FIN`, or when either side sent `RST`. `DATA` for an unknown stream is answered with `RST unknown_stream`; other frames for unknown streams are ignored.
- When the carrier dies, all streams are gone; nothing is reconnected.

## Control messages

Every control message is a JSON object with a `type`.

### wispd → agent

| `type` | fields |
|---|---|
| `config` | `protocol_version`, `token` (64 hex digits), `vsock_port` (optional), `watch_network` (optional, since 1.3), `engine` |
| `request` | `id` (u64), `request` |

```json
{"type":"config","protocol_version":{"major":1,"minor":6},"token":"5f…","vsock_port":1342177280,
 "engine":{"daemon":{"registry-mirrors":["https://mirror.example"]},
           "limits":{"memory_max":2147483648,"swap_max":0}}}
```

- `engine.daemon` holds the user's `daemon.json` settings (`[docker.daemon]` in config.toml). Both sides merge them with `wisp_agent_proto::daemon::merge` ([config.md](config.md#engine-settings-dockerdaemon) has the keys and the precedence). Settings that set a key Wisp owns (`hosts`, `containerd`, `cgroup-parent`, `data-root`, `native.cgroupdriver` in `exec-opts`, `containerd-snapshotter` in `features`) or carry invalid values make the agent answer `start_failed` (`invalid_argument`) before it touches cgroups; wispd validates them before it sends `config`.
- `engine.host_gateway` (optional): the Windows host's address, which wispd derives from `hello.network` ([config.md](config.md#hostdockerinternal)). The agent adds it to `daemon.json` as `host-gateway-ip` unless `engine.daemon` sets `host-gateway-ip` or `host-gateway-ips`, at the start and for every `apply_daemon`, so it never counts as a change.
- `watch_network` defaults to false. With protocol 1.3 on both ends, wispd requests snapshots if it detects a shared IPv4 address or cannot yet verify a Windows address. An explicit Docker gateway setting or a verified NAT gateway at startup disables polling. The agent reports the same fields as `hello.network` every 15 seconds. A session that started with a shared address continues to require one. An unresolved session can also discover a NAT gateway if Windows can bind that address. Wisp skips automatic aliases until it has a verified address.
- `engine.limits` (all optional, absent means `max`): `memory_max`, `swap_max` and `memory_high` in bytes, `cpus` as a float. `memory_high` is only accepted with `swap_max > 0` and applies to containers only ([ADR-012](adr/012-resource-limits-and-reclaim.md)). wispd computes them from `[resources]` and the `mem_total` of the `hello` (the default `memory_max` is half of it, at least 2 GiB), so they are known before the engine starts, and sends `apply_limits` when the config changes.

`request` is `{"name": …, "params": …}`:

| name | params | reply |
|---|---|---|
| `health` | – | `health` |
| `fast_task` | [Task request](fast.md#task-protocol) | `fast_task` with `code`, `stdout` and `stderr` (isolated WSL profile only, since 1.5, `run_peer` since 1.6) |
| `stats` | – | `stats` |
| `metrics` | – | `metrics`: `/wisp`, every container cgroup and the VM, see below (since 1.2) |
| `reclaim` | `"light"` or `"full"` | `reclaim` |
| `apply_limits` | limits as in `config` | `ok` |
| `apply_daemon` | `daemon.json` settings as `engine.daemon` | `daemon`: `{"mode": "unchanged" \| "reload" \| "restart", "changed": [keys]}` |
| `trim` | – | `trim`: `{"path": "/", "trimmed_bytes": u64, "elapsed_ms": u64}` |
| `fs_usage` | – | `fs_usage`: `{"total_bytes", "used_bytes", "available_bytes"}` of `/` |
| `watch_mounts` | `{"sources": [guest paths]}` | `mounts`: `{"pinned": u32, "truncated": bool}` (since 1.4, see [file events](#file-events)) |
| `file_events` | `{"paths": [guest paths]}` | `file_events`: `{"touched", "skipped", "failed", "pinned"}` (since 1.4) |
| `shutdown` | `{"timeout_ms": u64}` | `ok`, then `exiting` |

The `fast_task` actions `run` and `run_prepared` remain offline. The separate `run_peer` action requires all six fields in [the IPC example](ipc.md#methods). It uses the same canonical image ID and command bounds. `prepared` selects a cache-only lookup when true. `port` is a TCP port from 1 to 65535. `bridge` selects the private bridge and `fresh` requests a newly created network. All three switches are booleans. Unknown fields are rejected.

Each peer job gets its own network and `WISP_PEER=192.0.2.1:PORT`. The only destination is the same port on `127.0.0.1` inside the Fast engine's private network namespace. The request grants no access to the shared VM network, Windows loopback or other task networks.

### agent → wispd

| `type` | fields |
|---|---|
| `hello` | `protocol_version`, `agent_version`, `boot_id` (`/proc/sys/kernel/random/boot_id`), `mem_total` (`MemTotal` from `/proc/meminfo` in bytes; optional), `network` (optional: `default_gateway`, the IPv4 gateway of the default route with the lowest metric in `/proc/net/route`, and `addresses`, the guest's own IPv4 addresses from `/proc/net/fib_trie` in the subnets on that route's interface) |
| `ready` | `vsock_port` (when bound), `health`, `timings` (optional: `prepared_ms`, `containerd_ms` and `dockerd_ms`, when containerd was spawned and when containerd and dockerd first answered, in ms after the agent received `config`; wispd logs them in its start line) |
| `start_failed` | `error` |
| `response` | `id`, and `result` or `error` |
| `event` | `event`: `log`, `health` or `network` (since 1.3), `payload` |
| `exiting` | `reason` (`shutdown`, `host_closed`, `signal`, `fatal`), optional `error` |

```json
{"type":"response","id":2,"result":{"health":{"containerd":{"state":"running","pid":41,"restarts":0},
 "dockerd":{"state":"running","pid":57,"restarts":1,"last_exit":"killed by signal 9"},
 "versions":{"agent":"0.1.0","dockerd":"29.10.2","containerd":"v2.2.1"}}}}
{"type":"event","event":"log","payload":{"source":"dockerd","level":"info","message":"API listen on /var/run/docker.sock"}}
```

- Component states: `not_started`, `starting`, `running`, `restarting` (waiting for the backoff), `failed` (more than 5 crashes in 60 s), `stopping`, `stopped`. A `health` event is sent on every change.
- Errors: `{"code": …, "message": …, "issue": n}` with codes `invalid_argument`, `not_ready`, `not_implemented` (`issue` names the issue that implements it), `unsupported`, `io`, `protocol`, `internal`.
- Peers are compatible when the major `protocol_version` is equal. The agent answers a `config` with another major with `start_failed` (`protocol`). The current version is 1.6. A minor version adds features that the newer side uses only when the peer's `hello` or `config` announces them: since 1.1 the agent answers a probe with a proof of the token ([vsock data connections](#vsock-data-connections)), and wispd does not probe an agent that reports 1.0. Since 1.2 the agent answers `metrics`; an older agent ignores unknown requests without an answer, so wispd does not send it to an agent that reports 1.1. Likewise, wispd sends `watch_mounts` and `file_events` only to an agent that reports at least 1.4. The `fast_task` request requires 1.5 or later at each end and the dedicated [fast profile](fast.md). For `run_peer`, wispd requires 1.6 or later in `hello` and the agent requires 1.6 or later in `config`.
- Closing the agent's stdin (EOF on the carrier) acts like `shutdown` with the default timeout of 30 s. So do SIGTERM and SIGINT.

## vsock control channel

With `--control vsock:<port>` the agent needs `--control-secret`, a 32-byte secret as 64 hex digits that wispd generates per VM start and hands to the VM out of band:

- `file:<path>`: a file, for example in the initrd (preferred; nothing else in the VM can read it once the root filesystem is switched).
- `cmdline:<name>`: the kernel command-line parameter `<name>=<secret>`; the last occurrence wins. `/proc/cmdline` is readable inside containers, which is acceptable only because the agent accepts a single control connection per boot.

The agent listens on `VMADDR_CID_ANY:<port>` and accepts only CID 2. Each connection must send the 37-byte preamble with kind `C` and the secret as token (`"WSPD" | 'C' | secret`) within 2 s; the agent compares it in constant time and closes any connection with a wrong magic, kind or secret, or that stays silent, without an answer. Handshakes run concurrently. The first connection that passes becomes the carrier and the listener closes; from there the [carrier](#carrier) handshake follows. Without this, any host process that the VM's security descriptor admits could race wispd to the port and choose the data token (TC-23-2).

## vsock data connections

The agent listens on `AF_VSOCK` `VMADDR_CID_ANY:<vsock_port>` and accepts only peers with CID 2 (the host). Every connection starts with a 37-byte preamble that the agent reads within 2 s:

```text
"WSPD" | kind: u8 | token: [u8; 32]
```

- kind `D`: the agent compares the token in constant time, connects `/var/run/docker.sock` and splices both directions with 256 KiB buffers, forwarding half-close.
- kind `H` (VM discovery, since 1.1): the 32 bytes are a random nonce, not the token. The agent answers `"WSPA" | len: u16 | JSON {protocol_version, agent_version, boot_id, proof}` and closes. `proof` is `HMAC-SHA256(key = token, "wisp-probe-v1\0" | nonce)` as 64 hex digits.
- A wrong magic, kind (including `C`) or token closes the connection without an answer.

wispd finds the engine VM by probing the vsock port on every compute system in `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\HostComputeService\VolatileStore\ComputeSystem`, with a fresh nonce per probe. It accepts an answer only when the proof matches its token and nonce and, when the carrier's `hello` carried a `boot_id`, the answer carries the same `boot_id`. Only then does it send `D` preambles, and so the token, to that VM. A listener in another VM that wins the port therefore learns nothing it could use. The agent computes a proof for any host process that connects, which reveals nothing about the token either. wispd does not probe an agent whose `hello` reports protocol 1.0, which expected the token in the probe; with `transport = "auto"` it uses the stdio mux instead.

## UDP relay

`wisp-agent udp-relay <target>` is a separate process, not part of the control protocol ([#275](https://github.com/arellak/Wisp/issues/275)). wispd starts it with `wsl.exe --exec` as root for one published UDP port. `target` must be `127.0.0.1:<port>` or `[::1]:<port>`; the agent refuses any other address. Both directions of its stdio carry the same frames:

```text
flow: u32 | len: u16 | payload: [u8; len]   (big-endian, len ≤ 65507)
```

A flow is one Windows client address. For each new flow the agent opens a UDP socket connected to the target and sends the payload; every datagram that socket receives goes back with the same flow id. A flow without traffic for 120 s is closed, and at most 256 flows are open; datagrams for further flows are dropped. The relay exits when stdin ends, and on a truncated or oversized frame.

## What `wisp-agent serve` does in the guest

On `config`:

1. **Mounts.** It checks `/proc/self/mountinfo`: cgroup2 must be mounted at `/sys/fs/cgroup` (it mounts it when nothing is there and refuses a cgroup v1 mount), and `/run` must be a mount (it mounts a tmpfs otherwise). It creates `/etc/docker` and `/tmp` (mode 1777) when missing, and logs which `iptables` variant dockerd will use.
2. **cgroups** ([ADR-012](adr/012-resource-limits-and-reclaim.md)). All paths are relative to the cgroup2 mount of the agent's own cgroup namespace.
   - It writes `+cpu +memory +pids +io` to `/sys/fs/cgroup/cgroup.subtree_control`, **only for the controllers not yet enabled there**, once per start. On WSL that file belongs to the distro's own cgroup (`/wsl-user/distro-<N>`; the distro runs in its own cgroup namespace, measured on WSL 3.0.5), so it changes nothing for other distros. Under an own VM (ADR-013) it is the VM root.
   - It kills whatever a previous agent left in `/wisp`, creates `/wisp`, `/wisp/engine` and `/wisp/containers`, enables the four controllers in `/wisp` and `/wisp/containers`, moves itself into `/wisp/engine` (containerd and dockerd inherit it), sets `memory.low` of `/wisp/engine` to 64 MiB and writes the limits from `config`.
   - From `/wisp/engine` it reads the `containerd`, `dockerd`, `xtables-nft-multi` and `nft` binaries once in the background. WSL detaches the distro's disk when the distro stops, so each start finds a cold page cache; read sequentially, the binaries arrive faster than by page faults during the start. The pages count against `/wisp`, and its reclaim returns them.
   - On shutdown it moves itself back to its original cgroup, writes `cgroup.kill` on `/wisp`, removes the subtree and disables exactly the controllers it enabled.
   - runc (cgroupfs driver) additionally enables `cpuset`, `hugetlb` and `rdma` along the path to each container, including the root's `cgroup.subtree_control`. The agent leaves those; on WSL they disappear with the distro's cgroup when the distro stops.
3. **daemon.json.** It renders `/etc/docker/daemon.json` with `daemon::render`: the defaults (the same as the image's file), the `engine.daemon` settings, `host-gateway-ip` from `engine.host_gateway` and the owned keys `hosts: ["unix:///var/run/docker.sock"]`, `containerd: /run/containerd/containerd.sock`, `cgroup-parent: /wisp/containers`, `data-root: /var/lib/docker`, `exec-opts: native.cgroupdriver=cgroupfs` (last) and `features.containerd-snapshotter: false`, with sorted keys. It writes the result to `/etc/docker/.daemon.json.candidate`, runs `dockerd --validate --config-file` on it (30 s limit) and renames it over `daemon.json` after an fsync. A rejected file makes the start fail with `invalid_argument` and dockerd's message. Then it writes `/etc/docker/.daemon.json.checked`: the dockerd binary's device, inode, size, mtime and ctime, and the accepted text. When the next start renders the same text, `daemon.json` still holds it and the dockerd binary is the same, the agent skips the check and writes nothing.
4. **Engine.** It starts `containerd` at once and `dockerd --config-file /etc/docker/daemon.json` as soon as `daemon.json` is in place, without waiting for containerd. dockerd's containerd client dials through containerd's own dialer, which retries every 10 ms while the socket does not exist ([`pkg/dialer/dialer.go`](https://github.com/containerd/containerd/blob/main/pkg/dialer/dialer.go)), so the gRPC connection stays in "connecting" until containerd listens. A stale socket would fail the dial and start gRPC's backoff instead, so the agent removes it before it starts containerd. Measured with Docker 29.10.2 and containerd 2.4.3 (GH-158). It waits until containerd's socket accepts connections and dockerd's `/_ping` answers. Both run with a clean environment (`PATH`, `HOME=/root`, `TMPDIR=/tmp`) and their output becomes `log` events. `oom_score_adj` is -999 for the agent and containerd and -500 for dockerd; containers keep dockerd's default of 0.
5. **Supervision.** A crashed component restarts after 100 ms, doubling per crash within 60 s up to 5 s. The 6th crash within 60 s, or the 6th start in a row that never got ready (60 s readiness timeout), leaves it `failed`. When containerd restarts, dockerd reconnects by itself.
6. **Shutdown** (`shutdown`, EOF on the control channel, SIGTERM, SIGINT): SIGTERM to dockerd, which stops the containers; SIGKILL after the timeout. Then SIGTERM to containerd, SIGKILL after 10 s. Then the cgroup cleanup above, `exiting`, and exit code 0.

`apply_daemon` compares the new settings with the applied ones (`daemon::classify`) and lets `dockerd --validate` check the rendered file. When every changed key is reloadable, the agent replaces `daemon.json` as above and sends dockerd SIGHUP. Otherwise it changes nothing and answers `restart`: wispd restarts the engine after the user confirmed, and the new `config` carries the settings. Settings that Wisp or dockerd rejects are answered with `invalid_argument`; for dockerd's verdict the message starts with `dockerd rejects the settings:`. The check runs in a task of its own, so streams, pings, logs, signals and other requests keep flowing, and the answer can come after later requests' answers. `apply_daemon` requests run one at a time in the order they arrived, each compared with the result of the one before. A shutdown (including SIGTERM) during a check kills `dockerd --validate`, leaves `daemon.json` as it was and answers the request with `not_ready`.

`trim` issues `FITRIM` on `/`, the distro's `ext4.vhdx`, in a task of its own, so streams and other requests keep flowing; the answer can come after later requests' answers. `trimmed_bytes` is the kernel's count of discarded free space, which after a fresh mount is all of it, not what the host file shrank by ([disk.md](research/disk.md)). `fs_usage` is `statvfs("/")`, with `used_bytes` counting root-reserved blocks as free, like `df`.

### File events

WSL's drive mount delivers no inotify event for changes made on Windows, and without a metadata cache it builds a new inode for a directory whenever its dentry was dropped, so a watch on a subdirectory misses even changes made in the VM ([research](research/bind-mounts.md)). A single worker handles both request types in arrival order, independently of other traffic. A replacement registration cancels obsolete walks and changes. Superseded work and requests that exceed the bounded queue receive `not_ready`. A reserved slot lets an empty watch set release directories under pressure.

- `watch_mounts` replaces the set of bind sources. Sources must be absolute paths without `.`, `..` or empty components. The agent holds directories with `openat2(O_PATH | O_DIRECTORY | O_NOFOLLOW, RESOLVE_NO_SYMLINKS)` so later watches and touches share the same inode. It pins the source roots first, then walks breadth first, skipping `node_modules` and `.git`. If a root has too many immediate children to fit, the agent visits the other trees first and uses the remaining budget for shallow pins without scanning those children. It reports `truncated` when a level cannot fit, it hits the 20,000 directory cap or it encounters descriptor pressure. The upper quarter of the soft descriptor limit, or 128 descriptors if greater, stays out of the pin budget. The agent closes directories no source covers and releases all pins on an empty list.
- `file_events` first opens any directory among the paths that is not open yet, with its subdirectories, then sets each path's mode to its current mode through an `O_PATH` descriptor (`chmod` on `/proc/self/fd/<n>`), which raises `IN_ATTRIB` without changing content or times. Symlinks and special files are skipped, so are paths outside the sources or under `node_modules` or `.git`. A path that no longer exists releases the directories under it.

`metrics` reads, in one pass on the control loop, `memory.current`, `memory.max`, `memory.stat`, `cpu.stat`, `io.stat` and `pids.current` of `/wisp` and of each `/wisp/containers/<64 hex digits>` cgroup, the container's `Name` from `/var/lib/docker/containers/<id>/config.v2.json` (re-read only when the file's mtime changes), the interfaces except `lo` in `/proc/<pid>/net/dev` of the container's first process (none when it shares the agent's network namespace), and `MemTotal`, `MemAvailable`, `/proc/loadavg` and `/sys/devices/system/cpu/online`. `at_usec` is the agent's monotonic clock, so wispd computes CPU rates without the carrier's latency. `cgroup_id` is the inode of the cgroup's directory: a restarted container has a new cgroup and so a new id, which tells wispd not to compute a rate across the restart; wispd ignores it when it is missing. A container that exits while it is read is left out.

```json
{"metrics":{"at_usec":12000000,"vm":{"mem_total":8589934592,"mem_available":6442450944,"cpus":8,"load":[0.5,0.25,0.0]},
 "engine":{"memory":{"current":314572800,"max":4294967296,"anon":150994944,"file":104857600,"inactive_file":95420416},
           "cpu_usage_usec":81234000,"io":{"read":52428800,"write":10485760},"pids":41,"cgroup_id":1873},
 "containers":[{"id":"4f1c…","name":"web","usage":{…},"net":{"rx":1296,"tx":648}}]}}
```

`reclaim`, `stats` and `apply_limits` work as described in ADR-012; the policy of when to reclaim belongs to wispd (#39, [config.md](config.md#memory-reclaim)), and the defaults for the limits to wispd (#38). On the stdio control channel (WSL, whose VM runs the user's other distros), `reclaim` `full` is answered with `unsupported`: it would compact the memory of the whole VM. The agent does not reap orphans when it runs as PID 1 itself; under an own VM, start it as `tini -- wisp-agent serve` (`tini` is in the image).
