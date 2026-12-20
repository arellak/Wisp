# Control IPC

`wispd` is controlled by the GUI, the tray, the `wisp` CLI and a second `wispd` over a local, versioned JSON protocol ([ADR-005](adr/005-control-ipc.md)). Docker API traffic does not use this channel. The types live in the `wisp-ipc` crate; this document describes the wire format. The channel between wispd and `wisp-agent` is a different protocol, described in [agent-protocol.md](agent-protocol.md).

## Endpoint

| Platform | Address |
|---|---|
| Windows | named pipe `\\.\pipe\wisp-<user-sid>`, e.g. `\\.\pipe\wisp-S-1-5-21-…-1001` |
| macOS / Linux | Unix socket `wisp.sock` in `$XDG_RUNTIME_DIR`, or in `~/.wisp/run` when that is not set |

`wisp_ipc::Endpoint::for_current_user()` is the only place that derives the address. Tests use `Endpoint::named("wisp-test-…")` with a unique name; `wispd --endpoint <name>` (hidden flag, also `WISP_IPC_ENDPOINT`) serves under such a name.

### Access control (macOS / Linux)

- The socket directory is per user. wispd creates `~/.wisp/run` with mode `0700` and refuses to bind when the directory is not owned by the current user or is accessible by group or others. There is no fallback to a shared temp directory.
- An advisory `flock` on `<name>.lock` next to the socket is the single-instance lock. Only the lock holder removes a stale socket and binds, so two starting instances cannot both delete and recreate it.
- On exit wispd removes the socket only while the lock file it holds is still the one at that path; it never deletes a socket that a newer instance owns.

### Access control (Windows)

wispd creates every pipe instance with the security descriptor

```
O:<user-sid>D:P(A;;GA;;;<user-sid>)
```

- **Owner** is the current user, also when wispd runs elevated (an elevated token would otherwise make `Administrators` the owner).
- **DACL** is protected (`P`, nothing inherited) and has a single ACE: generic all for the current user's SID. Windows checks the DACL on every `CreateFile` of the pipe. A token whose user is a different account matches no ACE and gets `ERROR_ACCESS_DENIED`, whether it belongs to another interactive user, a service or a network logon. The default pipe DACL, which grants `Everyone` read access, is not used.
- `SYSTEM` and `Administrators` are deliberately not listed. wispd is a per-user process (ADR-003) and no service talks to it. Accounts that hold privileges to bypass access checks (taking ownership, debugging the process) can reach the user's session anyway, so granting them access would add surface without adding a use case.
- Remote clients are rejected (`PIPE_REJECT_REMOTE_CLIENTS`).
- Without an explicit mandatory label the pipe has the default medium integrity, no-write-up policy, so low-integrity processes of the same user (sandboxed renderers) cannot open it for writing.
- The first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, so wispd never joins a pipe someone else created first.
- Clients check that the pipe's owner SID is their own user SID before the handshake. A pipe pre-created by another account (name squatting) fails with `ClientError::Untrusted` (`permission_denied`) instead of receiving commands or config.
- Clients connect with the default `SECURITY_IDENTIFICATION` quality of service, so the server cannot impersonate them.

On Windows, `cargo test -p wisp-ipc --lib control_and_docker_pipes_remain_private_across_accepts`
reads the owner and protected DACL from client handles on two consecutive connections to
each listener. It uses disposable names for both the control and Docker pipes. Windows maps
generic all to file all access on these handles.

The second-account check remains pending (GH-25). On a disposable machine, start
wispd as standard user A. As standard user B, use
`[System.IO.Directory]::GetFiles('\\.\pipe\') | Select-String wisp` to identify
user A's control and Docker pipes. For each name, create a client with
`[System.IO.Pipes.NamedPipeClientStream]::new('.', $name, 'InOut')` using the
bare pipe name. Calling `.Connect(1000)` must throw `UnauthorizedAccessException`
on both pipes. Dispose each client after the check.

## Framing

Every message is one frame: a `u32` little-endian length, then that many bytes of UTF-8 JSON. Frames larger than 16 MiB (`MAX_FRAME_LEN`) are rejected: the sender refuses to write them (`CodecError::FrameTooLarge`), and a receiver that reads such a header sends an `error` message and closes the connection without allocating the body.

## Handshake

The client's first message is `hello`. The server answers `hello_ack`, or an `error` and closes the connection.

```json
{"type":"hello","protocol_version":{"major":1,"minor":13},"client":{"name":"wisp-cli","version":"0.1.0"}}
{"type":"hello_ack","protocol_version":{"major":1,"minor":13},"server":{"name":"wispd","version":"0.1.0"}}
```

The current version is 1.13. Version 1.13 adds the `run_peer` action to `fast_task`. Version 1.12 adds the opt-in `fast_task` method. Version 1.11 adds the topic `quit`. Version 1.10 adds `set_config_with_telemetry` for explicit changes to the performance reporting preference. Version 1.9 adds optional `reboot_required` to `UpdateState`. Version 1.8 adds optional `lazy_start` to `EngineStats`. Version 1.7 adds the methods `get_update`, `check_update`, `install_update` and `downgrade_update` and the topic `update`. Version 1.6 adds optional params for `disk_compact`. Version 1.5 adds optional `transport` to `EngineVersions`. Version 1.4 adds typed confirmation for engine reset and purge. 1.1 added the methods `get_stats` and `get_engine_versions` and the topic `oom`. 1.2 added the methods `disk_usage`, `disk_trim` and `disk_compact`, optional params for `show_gui`, and the topic `show_gui`. 1.3 added the method `get_metrics` and the topic `metrics`. An older wispd answers a newer method with `unknown_method` and rejects a newer topic with `invalid_argument`. Peers are compatible when the **major** versions are equal. A different major version is rejected with `ipc_version_mismatch` by wispd, and the client checks the `hello_ack` the same way. Minor versions add methods, actions, topics or optional fields (see [Forward compatibility](#forward-compatibility)). wispd closes connections that send no `hello` within 5 s.

## Messages

All messages carry a `type`. Client to server:

| `type` | Fields | Answer |
|---|---|---|
| `hello` | `protocol_version`, `client` | `hello_ack` or `error` |
| `request` | `id` (u64, chosen by the client), `method` | `response` with the same `id` |
| `subscribe` | `id`, `topic` | `response` with `"result":"ok"`; afterwards `event`s for the topic |
| `unsubscribe` | `id`, `topic` | `response` with `"result":"ok"` |

Server to client:

| `type` | Fields |
|---|---|
| `hello_ack` | `protocol_version`, `server` |
| `response` | `id` and either `result` or `error` |
| `event` | `topic`, `payload` |
| `error` | `error`: a problem not tied to a request id (bad frame, invalid JSON, missing hello) |

Requests on one connection run concurrently, so responses can arrive out of order; match them by `id`. wispd runs at most 32 requests per connection at a time. Further requests are not rejected: wispd stops reading from that connection until a slot frees up, so the client sees backpressure. Messages are handled in the order they arrive.

Subscribing is acknowledged only after the server-side subscription exists, so every event published after the acknowledgement is delivered. Subscriptions are per connection and per topic: subscribing twice to a topic is harmless, and one `unsubscribe` ends it.

### Subscriptions in the Rust client

`wisp_ipc::Client` fans events out locally. Every `Client::subscribe` returns its own `Subscription` and sends `subscribe` (idempotent on the server). Dropping a `Subscription` removes only that subscriber; when the last local subscriber of a topic goes away, the client sends `unsubscribe`. The subscriber table and the outgoing queue are updated under one lock, so the order of `subscribe` and `unsubscribe` frames on the wire matches the order of the local changes, and concurrent subscribe and drop calls cannot leave the server subscribed without a local subscriber or the other way round.

```json
{"type":"request","id":3,"method":{"name":"get_state"}}
{"type":"response","id":3,"result":{"state":{"status":"stopped"}}}
{"type":"request","id":4,"method":{"name":"start_engine"}}
{"type":"response","id":4,"error":{"code":"not_implemented","message":"`start_engine` is not implemented yet"}}
{"type":"subscribe","id":5,"topic":"engine_state"}
{"type":"response","id":5,"result":"ok"}
{"type":"event","topic":"engine_state","payload":{"status":"running"}}
```

## Methods

`method` is `{"name": <name>}` plus `"params"` for methods that take arguments.

| Name | Params | Result |
|---|---|---|
| `get_state` | | `{"state": EngineState}` |
| `start_engine` | | `"ok"` |
| `stop_engine` | | `"ok"` |
| `restart_engine` | | `"ok"` |
| `get_config` | | `{"config": Config}` |
| `set_config` | `Config` | `"ok"` after validation and atomic save. Keeps the current telemetry preference even if a stale client sends a different value. |
| `set_config_with_telemetry` | `Config` | `"ok"` after the same validation and save. Requires an explicit `general.telemetry` boolean. Only use when the user changes that preference. |
| `reset_engine` | `"RESET WISP"` | `"ok"` after deleting the managed engine disk, reinstalling and starting an empty engine (since 1.4) |
| `purge_engine` | `"PURGE WISP"` | `"ok"` after deleting the managed engine disk. The next start installs a new engine (since 1.4) |
| `get_version` | | `{"version": {"version": "0.1.0", "protocol_version": {"major":1,"minor":13}}}` |
| `fast_task` | [Task request](fast.md#task-protocol) | `{"fast_task":{"code":0,"stdout":[],"stderr":[]}}` (isolated WSL profile only, since 1.12, `run_peer` since 1.13) |
| `get_engine_versions` | | `{"engine_versions": EngineVersions}`, or `{"engine_versions": null}` while the engine is not running (since 1.1) |
| `shutdown` | | `"ok"`; wispd then closes all connections and exits |
| `show_gui` | optional `{"page": GuiPage}` (since 1.2) | `"ok"`; see [Showing the GUI](#showing-the-gui) |
| `get_stats` | | `{"stats": EngineStats}`; `engine_not_running` while the engine is stopped (since 1.1) |
| `disk_usage` | | `{"disk": DiskReport}`: the VHDX's file size and allocated size, sparse mode, the drive's free space, ext4 usage and `docker system df` (the last two only while the engine runs), and `warnings` (since 1.2) |
| `disk_trim` | | `{"disk_trim": {"discarded_bytes", "elapsed_ms", "allocated_before", "allocated_after"}}`; `engine_not_running` while stopped (since 1.2) |
| `disk_compact` | optional `{"running_engine": "stop" \| "keep"}` (since 1.6) | `{"disk_compact": {"method": "trim" \| "wsl_compact", "allocated_before", "allocated_after", "sparse"}}`; may start and stop the engine ([disk.md](research/disk.md)); `engine_busy` while the engine starts or stops or another compaction runs (since 1.2). A disk that is not sparse yet is compacted with the engine stopped, which stops its containers: `"keep"` answers `conflict` instead when the engine runs, for a client that did not ask the user because the engine was stopped when it looked. Without params, or with `null`, a running engine is stopped, as in 1.2. |
| `get_metrics` | | `{"metrics": [MetricsSample, ...]}`: the last samples of the `metrics` topic, oldest first, at most 150 (5 min); empty before anyone subscribed (since 1.3) |
| `get_update` | | `{"update": UpdateState}`; see [Updates](#updates) (since 1.7) |
| `check_update` | | `{"update": UpdateState}` right away; the check and the download run in the background and report on the `update` topic. `update_unavailable` when this wispd does not update itself, `conflict` while a downgrade is offered (since 1.7) |
| `install_update` | `{"version": "0.2.0", "stop_containers": false}` | `"ok"`, after which wispd stops the engine and exits for the installer. `not_found` without an offer, `conflict` for another version or while containers run and `stop_containers` is not `true`, `update_rejected` when the downloaded package changed (since 1.7) |
| `downgrade_update` | `{"version": "0.1.0"}` | `"ok"`; downloads the offered earlier version and installs it like an update. `not_found` without an offer (since 1.7) |

`fast_task` requires IPC 1.12 or later in both `hello` and `hello_ack`. Only `run_peer` grants network access. It requires IPC 1.13 and [agent protocol 1.6](agent-protocol.md). The client checks the daemon version before submitting a group. A request outside the negotiated IPC version fails with `ipc_version_mismatch`. If the agent is too old, wispd returns `not_implemented` without sending the task. There is no retry with different settings.

The following request allows this job to connect over TCP to `192.0.2.1:8080`. The destination is port 8080 on the Fast engine's private loopback interface. The protocol accepts no destination address, host mapping or list of ports.

```json
{"type":"request","id":9,"method":{"name":"fast_task","params":{
  "action":"run_peer","image":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "argv":["/bin/true"],"prepared":true,"port":8080,"bridge":false,"fresh":false
}}}
```

`EngineStats` describes the engine's cgroup `/wisp` ([ADR-012](adr/012-resource-limits-and-reclaim.md)), read from the agent at the time of the request:

```json
{"memory_current":314572800,"memory_max":4294967296,"memory_file":104857600,"vm_memory":8323072000,
 "oom_kills":0,"cpu_usage_usec":81234000,"cpu_throttled_usec":0,
 "last_reclaim":{"at":1765459200,"memory_before":1288490188,"memory_after":209715200,
                 "vm_working_set_before":1610612736,"vm_working_set_after":536870912},
 "lazy_start":{"at":1765459100,"client":{"pid":4321,"exe":"docker.exe","parent":"pwsh.exe"},
               "request":"GET /containers/json"}}
```

- `memory_current` covers the engine, all containers, builds and their page cache; `memory_max` is absent without a limit; `memory_file` is the page cache in it.
- `vm_memory` is the VM's `MemTotal`. On WSL the VM is shared with the user's other distros.
- `oom_kills` counts processes killed at the limit since the engine started.
- `last_reclaim` is the last memory reclaim (#39); the `vm_working_set_*` values are the `vmmemWSL` working set, which includes other distros.
- `lazy_start` is the Docker API request that started this engine run (`engine.lazy_start`, #171), absent when the engine was started any other way (since 1.8). `at` is when the start began, in Unix seconds. `client` is the process behind the pipe connection: `pid` when Windows reported it, `exe` when the process list had it, and `parent`, the program that ran it, only for the docker CLI, compose, buildx and `wisp.exe`. `request` is the method and path without the API version and the query.

The optional `transport` field reports the active connection (`hvsocket` or `stdio`) selected by wispd, including automatic fallback. The other fields of `EngineVersions` describe what wisp-agent read from dockerd's `/version` when dockerd started: `{"agent": "0.1.0", "dockerd": "29.1.3", "containerd": "v2.2.1"}`; `dockerd` and `containerd` are missing when the agent could not read them. wispd asks the agent over its control channel, not through the Docker API relay, so reading it is not engine use and does not keep an idle engine running; `wisp status` uses it for that reason. A wispd older than 1.1 answers `unknown_method`.

`Config` is the same structure as `config.toml` ([config.md](config.md)) in JSON, with durations as strings (`"5m"`) and sizes as strings (`"4GiB"`). `set_config` rejects unknown fields with `invalid_argument`, so a setting the daemon does not know is never silently dropped. `docker.daemon` is the exception: it is a `daemon.json` object, and keys without a typed field pass through. A `docker.daemon` value with the wrong JSON type is rejected with `invalid_argument`; one that sets a key Wisp owns or would break the engine with `config_invalid`, and the message names the key ([config.md](config.md#engine-settings-dockerdaemon)). A `Config` read with `get_config` ignores unknown fields (see below).

### Unknown methods and invalid messages

The server decodes each frame in two steps, so malformed input yields a typed answer instead of a dropped connection:

| Input | Answer |
|---|---|
| `request` with a method name the server does not know | `response` for that `id` with `unknown_method` |
| known method, wrong `params` | `response` with `invalid_argument` |
| `subscribe`/`unsubscribe` with an unknown topic | `response` with `invalid_argument` |
| any other message without a usable `id`, or a frame that is not JSON | `error` with `ipc_protocol`; the connection stays open |
| oversized or truncated frame | `error` with `ipc_protocol`; the connection is closed |

### Forward compatibility

A newer wispd may send fields, variants or topics an older client does not know. Clients decode each frame to JSON first and then to the typed message:

| Server message | Client behaviour |
|---|---|
| unknown fields in a known structure (also inside `Config`) | ignored |
| `response` that does not decode (e.g. an unknown `EngineState` status) | the request with that `id` fails with `ipc_protocol`; the connection stays open |
| `event` that does not decode | dropped with a warning |
| anything else that does not decode, or a frame that is not JSON | ignored with a warning |

A client that reads, changes and writes back the config therefore resets fields it does not know to their defaults; such clients should match the daemon version.

### Timeouts

Every request in the Rust client has a deadline: 30 s by default (`REQUEST_TIMEOUT`), 5 min for `start_engine`, `stop_engine`, `restart_engine`, `disk_usage` and `fast_task` (`ENGINE_REQUEST_TIMEOUT`), 1 h for `disk_trim` and `disk_compact` (`DISK_REQUEST_TIMEOUT`). The fast client sets a 125 s deadline for `fast_task` and wispd allows 120 s for its agent response. `Client::request_with_timeout` sets the client deadline per call. A request that runs out of time fails with `ipc_timeout`; a late response for it is ignored.

## Topics and events

| Topic | Payload |
|---|---|
| `engine_state` | `EngineState` |
| `log` | `{"level": "error"\|"warn"\|"info"\|"debug"\|"trace", "target": "...", "message": "..."}` |
| `oom` | `{"kills": 1, "total": 3, "memory_max": 536870912}`: the kernel killed `kills` processes in the engine for going over `resources.memory_max` (`total` since the engine started). wispd checks every 10 s while the engine runs ([engine poll](#the-engine-poll)). Since 1.1. |
| `show_gui` | `{"page": GuiPage}`, `page` optional; only wisp-gui subscribes. Since 1.2. |
| `metrics` | `MetricsSample`, every 2 s while at least one client subscribes; see [Resource metrics](#resource-metrics). Since 1.3. |
| `update` | `UpdateState`, on every change; see [Updates](#updates). Since 1.7. |
| `quit` | no payload; sent when the user quits Wisp from the tray, shortly before wispd exits. wisp-gui closes. Since 1.11. |

`EngineState` is `{"status": ...}` with status `not_installed`, `stopped`, `starting`, `running`, `stopping` or `failed`; `failed` adds `code` and `message`:

```json
{"status":"failed","code":"engine_start_timeout","message":"dockerd did not answer within 60s"}
```

Events are fanned out through a bounded buffer per topic. A client that falls more than 256 events behind loses the oldest ones (logged by wispd); clients should re-read state with `get_state` if they care.

### Resource metrics

wispd collects metrics only while at least one connection subscribes to `metrics`; without a subscriber it makes no calls for them. The 10 s [engine poll](#the-engine-poll) runs regardless. All subscribers share one sample per 2 s tick. A sample costs one `metrics` request to wisp-agent, which reads `/wisp` and every container cgroup in one pass ([agent-protocol.md](agent-protocol.md#control-messages)), and two process queries on Windows. Per-container numbers come from the container cgroups, not from the Docker stats API: that would be one request per container through the relay, which also counts as engine use and keeps an idle engine running. Collection stops at the first tick without a subscriber; rates start over when it resumes.

```json
{"at":1765459200000,
 "host":{"wispd":{"working_set":18874368,"cpu_percent":0.1},
         "vmmem":{"working_set":1288490188,"cpu_percent":4.2}},
 "vm":{"mem_total":16696451072,"mem_available":14495514624,"cpus":16,"load":[0.31,0.2,0.08]},
 "engine":{"memory":{"used":219152384,"current":314572800,"max":4294967296,"anon":150994944,"file":104857600},
           "cpu_percent":3.1,"block_io":{"read_bytes":52428800,"write_bytes":10485760},"pids":41},
 "containers":[{"id":"4f1c…","name":"web","memory":{"used":8388608,"current":9437184,"anon":7340032,"file":1048576},
                "cpu_percent":0.4,"block_io":{"read_bytes":0,"write_bytes":0},
                "net":{"rx_bytes":1296,"tx_bytes":648},"pids":3}],
 "disk":DiskReport}
```

- `cpu_percent` is percent of one core, like `docker stats` (two busy cores are 200). It is missing in the first sample after collection starts, and in the first sample after a container or the engine restarted: the agent reports each cgroup's inode, which is new for a new cgroup, so a restart within one tick is caught even when the new counter has already passed the old one. With an agent that does not report it, only a counter that went back counts as a restart.
- `host.wispd` is wispd itself; `host.vmmem` is `vmmemWSL`, the WSL VM, which also runs the user's other distros. Either is missing when Windows does not answer the process query.
- `vm`, `engine` and `containers` are missing while the engine is not running, when its wisp-agent is older than agent protocol 1.2 or did not report its version (it would not answer `metrics`), and in a sample whose `metrics` request failed or took longer than 5 s. CPU rates start over after such a sample. `engine` is the cgroup `/wisp` (engine and containers). `memory.used` is `current` minus the inactive page cache, which `docker stats` reports as usage; `max` is missing without a limit.
- `containers` lists every container cgroup under `/wisp/containers` with its full id and the name from dockerd; `name` is missing when dockerd's `config.v2.json` cannot be read. `block_io` and `net` are totals since the container started; `net` is missing for `--network host` (the VM's own namespace), for `--network none` (only `lo`) and for a container without a process.
- `disk` is the `disk_usage` report without `docker system df`. Collection starts alongside the other metrics on the first tick and every 15 ticks (30 s) thereafter. The optional reading is omitted if it takes longer than 500 ms. The dashboard and CLI expire a previous disk reading after 32 s.

An engine state change cancels an in-flight sample and resets the guest CPU counters and disk schedule. Windows process counters continue. The dashboard uses `get_metrics` to seed its charts and waits for a live event before showing current values. Missing metrics alone do not indicate that the engine has stopped.

`wisp stats` shows the samples like `docker stats` (`--no-stream`, `--json`); `wisp status --watch` adds the summary to the status and reads the status again with every sample. Against a wispd older than 1.3 it shows the status once, then the error.

### The engine poll

While the engine runs, wispd sends wisp-agent one `stats` request every 10 s, whether or not anyone subscribes. It reads six small files of `/wisp` and has three users: the `oom` event (the `oom_kill` counter in `memory.events`), the engine's memory in the tray's tooltip, and the decision when to [reclaim memory](config.md#memory-reclaim) after a pull or build. While the engine is stopped it does not run.

If a poll fails or takes over 5 s, the tray hides the previous memory reading. Every engine transition cancels the old poll and releases its agent connection. A restart can produce a single `Running` notification when transitions happen quickly. In that case wispd still reacquires the connection and applies resource limits to the new engine.

#41 asks for "no periodic calls without subscribers". wispd reads that as "no metrics sampling without subscribers", and keeps the poll (GH-96):

- Watching `memory.events` in the agent and pushing OOM kills as an event would replace one of the three users only. The tooltip has no hover callback to read the memory on demand, and the reclaim decision needs the page cache at the time the API has gone quiet.
- While the engine runs, the idle shutdown asks dockerd for its containers every 1–30 s anyway (`engine.idle_timeout` / 5), so the engine is never free of periodic calls while it runs.
- It is cheap. Measured by `metrics_match_docker_stats_and_cost_little` (`crates/wispd/tests/metrics_wsl.rs`, 2026-12-11, two containers running): one poll takes 2.1 ms from request to answer (median, max 2.4 ms), and over 62 s without subscribers wispd used no CPU time that Windows could measure (its resolution is 15.6 ms), with 7 polls in that window.

### Showing the GUI

`show_gui` opens the Wisp app (sent by the tray, by a second `wispd --show`, or by any client). `GuiPage` is one of `dashboard`, `containers`, `compose`, `images`, `volumes`, `networks`, `settings`, `troubleshoot`; without a page the app keeps the page it shows.

1. A running wisp-gui subscribes to the `show_gui` topic while it is connected. When at least one subscriber exists, wispd publishes the request as a `show_gui` event and answers `ok`. The app switches to the page, restores the window if it is minimized and brings it to the front.
2. Otherwise wispd starts `wisp-gui.exe` from its own directory with `--page <page>` (and its `--endpoint`/`--docker-pipe` overrides). While that process runs and has not subscribed yet, further requests within 20 s do not start a second one.
3. Without a `wisp-gui.exe` next to wispd the answer is `not_found`; a failed start is `io`.

A client older than 1.2 sends `{"name":"show_gui"}` without `params`; wispd reads that as `{}`.

### Updates

`UpdateState` is what the tray and the GUI show about updates ([install.md](install.md#automatic-updates)):

```json
{"current":"0.1.0","checked_at":1765459200,
 "phase":{"status":"available","version":"0.2.0","notes":"…","size":48213504,"min_distro_version":"0.1.0"}}
```

`checked_at` is the last successful check in Unix seconds, absent before the first. `reboot_required` is the version of the last install when msiexec finished it but Windows needs a restart to replace files that were in use (exit code 3010 or 1641); absent otherwise (since 1.9). The tray shows a notification for it. `phase.status` is one of:

- `disabled` with `reason`: this wispd does not update itself (a test instance, a build with the placeholder key, a copy outside `%LOCALAPPDATA%\Wisp\bin`), or `updates.check` is off; `check_update` still works in the second case
- `idle`, `checking`, `downloading` with `version`
- `available` with `version`, `notes`, `size` and `min_distro_version`: the manifest's signature and the package's SHA256 and size are verified
- `installing` with `version`: wispd exits for the installer
- `failed` with `code` (`update_rejected` for a bad signature, hash, size or URL; `update_unavailable` for a network or HTTP error) and `message`
- `rollback_offered` with `version` and `message`: the engine failed its first start after the update; `downgrade_update` installs `version` again

## Errors

Every error is `{"code": ErrorCode, "message": "..."}`. `code` is a stable snake_case `wisp_core::ErrorCode`; `message` is for humans. Codes used by the protocol itself:

| Code | Meaning |
|---|---|
| `ipc_unavailable` | wispd is not running (no pipe), or the connection closed |
| `ipc_protocol` | malformed frame or message, missing hello |
| `ipc_version_mismatch` | incompatible major protocol version |
| `ipc_timeout` | wispd did not answer a request in time (client side) |
| `unknown_method` | the server does not know the method |
| `invalid_argument` | wrong params or topic |
| `not_implemented` | the method exists but wispd cannot do it yet |
| `permission_denied` | the pipe belongs to another account |
| `update_rejected` | an update manifest or package failed verification (since 1.7) |
| `update_unavailable` | no update could be read, or this wispd does not update itself (since 1.7) |

## Single instance

The control endpoint doubles as the single-instance lock (ADR-003). `wisp_ipc::acquire` tries to create the first pipe instance (on macOS / Linux: to take the `flock` on `<name>.lock` and bind the socket):

1. Success: this process is the primary wispd and serves the endpoint.
2. The pipe exists: connect and send `hello`. If it answers, this process is secondary: `wispd` logs that wispd is already running, sends `show_gui` when started with `--show`, and exits with code 0.
3. The pipe exists but does not answer as wispd (or belongs to another account): wispd exits with an error. If it vanished in between (the old wispd just exited), binding is retried.

## Rust API

```rust
let client = wisp_ipc::Client::connect(&Endpoint::for_current_user()?, PeerInfo::new("wisp-cli")).await?;
let state = client.get_state().await?;
let reply = client.request_with_timeout(Method::GetVersion, Duration::from_secs(2)).await?;
let mut states = client.subscribe(Topic::EngineState).await?;
while let Some(Event::EngineState(state)) = states.recv().await { /* ... */ }
drop(states); // unsubscribes once no other local subscriber of the topic is left
```

On the server side, wispd implements `wisp_ipc::Handler` and publishes events through an `EventBus` shared with `wisp_ipc::Server`.
