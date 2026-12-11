# Control IPC

`wispd` is controlled by the GUI, the tray, the `wisp` CLI and a second `wispd` over a local, versioned JSON protocol ([ADR-005](adr/005-control-ipc.md)). Docker API traffic does not use this channel. The types live in the `wisp-ipc` crate; this document describes the wire format.

## Endpoint

| Platform | Address |
|---|---|
| Windows | named pipe `\\.\pipe\wisp-<user-sid>`, e.g. `\\.\pipe\wisp-S-1-5-21-…-1001` |
| macOS / Linux | Unix socket `wisp.sock` in `$XDG_RUNTIME_DIR` (or the temp dir) |

`wisp_ipc::Endpoint::for_current_user()` is the only place that derives the address. Tests use `Endpoint::named("wisp-test-…")` with a unique name; `wispd --endpoint <name>` (hidden flag, also `WISP_IPC_ENDPOINT`) serves under such a name.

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

Verified automatically: the integration tests create, serve and connect to real pipes; the DACL and owner shown above were read back with `Get-Acl` on a running wispd. **Pending:** opening the pipe from a second Windows account (expected: access denied) has not been verified manually yet (GH-25). To check, start wispd as user A, then as user B run `[System.IO.Directory]::GetFiles('\\.\pipe\') | sls wisp` to find the name and `New-Object System.IO.Pipes.NamedPipeClientStream '.', 'wisp-<sid-of-A>', 'InOut'` followed by `.Connect(1000)`: it must throw `UnauthorizedAccessException`.

## Framing

Every message is one frame: a `u32` little-endian length, then that many bytes of UTF-8 JSON. Frames larger than 16 MiB (`MAX_FRAME_LEN`) are rejected: the sender refuses to write them (`CodecError::FrameTooLarge`), and a receiver that reads such a header sends an `error` message and closes the connection without allocating the body.

## Handshake

The client's first message is `hello`. The server answers `hello_ack`, or an `error` and closes the connection.

```json
{"type":"hello","protocol_version":{"major":1,"minor":0},"client":{"name":"wisp-cli","version":"0.1.0"}}
{"type":"hello_ack","protocol_version":{"major":1,"minor":0},"server":{"name":"wispd","version":"0.1.0"}}
```

Peers are compatible when the **major** versions are equal. A different major version is rejected with `ipc_version_mismatch` by wispd, and the client checks the `hello_ack` the same way. Minor versions add methods, topics or optional fields; clients ignore server messages they cannot decode. wispd closes connections that send no `hello` within 5 s.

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

Requests on one connection run concurrently, so responses can arrive out of order; match them by `id`. Subscribing is acknowledged only after the server-side subscription exists, so every event published after the acknowledgement is delivered. Subscribing twice to a topic is harmless.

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
| `set_config` | `Config` | `"ok"`; validated, then written atomically to `config.toml` |
| `get_version` | | `{"version": {"version": "0.1.0", "protocol_version": {"major":1,"minor":0}}}` |
| `shutdown` | | `"ok"`; wispd then closes all connections and exits |
| `show_gui` | | `"ok"` (sent by a second `wispd --show`) |

`Config` is the same structure as `config.toml` ([config.md](config.md)) in JSON, with durations as strings (`"5m"`) and sizes as strings (`"4GiB"`). Unknown config fields are rejected.

Until the engine supervisor lands (#24), wispd answers `start_engine`, `stop_engine`, `restart_engine` and `show_gui` with `not_implemented`.

### Unknown methods and invalid messages

The server decodes each frame in two steps, so malformed input yields a typed answer instead of a dropped connection:

| Input | Answer |
|---|---|
| `request` with a method name the server does not know | `response` for that `id` with `unknown_method` |
| known method, wrong `params` | `response` with `invalid_argument` |
| `subscribe`/`unsubscribe` with an unknown topic | `response` with `invalid_argument` |
| any other message without a usable `id`, or a frame that is not JSON | `error` with `ipc_protocol`; the connection stays open |
| oversized or truncated frame | `error` with `ipc_protocol`; the connection is closed |

## Topics and events

| Topic | Payload |
|---|---|
| `engine_state` | `EngineState` |
| `log` | `{"level": "error"\|"warn"\|"info"\|"debug"\|"trace", "target": "...", "message": "..."}` |

`EngineState` is `{"status": ...}` with status `not_installed`, `stopped`, `starting`, `running`, `stopping` or `failed`; `failed` adds `code` and `message`:

```json
{"status":"failed","code":"engine_start_timeout","message":"dockerd did not answer within 60s"}
```

Events are fanned out through a bounded buffer per topic. A client that falls more than 256 events behind loses the oldest ones (logged by wispd); clients should re-read state with `get_state` if they care.

## Errors

Every error is `{"code": ErrorCode, "message": "..."}`. `code` is a stable snake_case `wisp_core::ErrorCode`; `message` is for humans. Codes used by the protocol itself:

| Code | Meaning |
|---|---|
| `ipc_unavailable` | wispd is not running (no pipe), or the connection closed |
| `ipc_protocol` | malformed frame or message, missing hello |
| `ipc_version_mismatch` | incompatible major protocol version |
| `unknown_method` | the server does not know the method |
| `invalid_argument` | wrong params or topic |
| `not_implemented` | the method exists but wispd cannot do it yet |
| `permission_denied` | the pipe belongs to another account |

## Single instance

The control endpoint doubles as the single-instance lock (ADR-003). `wisp_ipc::acquire` tries to create the first pipe instance:

1. Success: this process is the primary wispd and serves the endpoint.
2. The pipe exists: connect and send `hello`. If it answers, this process is secondary: `wispd` logs that wispd is already running, sends `show_gui` when started with `--show`, and exits with code 0.
3. The pipe exists but does not answer as wispd (or belongs to another account): wispd exits with an error. If it vanished in between (the old wispd just exited), binding is retried.

## Rust API

```rust
let client = wisp_ipc::Client::connect(&Endpoint::for_current_user()?, PeerInfo::new("wisp-cli")).await?;
let state = client.get_state().await?;
let mut states = client.subscribe(Topic::EngineState).await?;
while let Some(Event::EngineState(state)) = states.recv().await { /* ... */ }
```

On the server side, wispd implements `wisp_ipc::Handler` and publishes events through an `EventBus` shared with `wisp_ipc::Server`.
