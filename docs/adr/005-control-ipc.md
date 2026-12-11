# ADR-005: Control IPC: versioned JSON protocol over the \\.\pipe\wisp named pipe

- Status: Accepted (2026-12-11)
- Issue: [#6](https://github.com/arellak/Wisp/issues/6)

## Context
The GUI and the CLI need to query and control `wispd`: engine state, start and stop, settings, metrics, migration progress and diagnostics. Docker API calls do not go through this channel; they use the Docker pipe (#7).

## Decision
- Transport: a Windows named pipe `\\.\pipe\wisp-<user-sid>`, with an ACL that allows only the current user. It is called `\\.\pipe\wisp` below.
- Framing: length-prefixed (u32 LE) JSON messages. Types are defined once in `wisp-ipc` using `serde`.
- Message kinds:
  - `Request { id, method }` → `Response { id, result | error }`
  - `Subscribe { topic }` → a stream of `Event` messages: engine state changes, metrics ticks, migration progress, log lines.
- The first message is `Hello { protocol_version, client }`. wispd rejects incompatible major versions with a clear error, so a GUI from one version never silently misreads a daemon from another.
- Methods are typed Rust enums, not stringly-typed. The protocol is documented in `docs/ipc.md`.
- macOS later uses a Unix domain socket with the same framing (#8).

## Alternatives considered
- gRPC or tonic: heavy dependencies and codegen for a local, single-user channel.
- HTTP on localhost: any local process could reach it, and it needs auth.
- Making the Docker API pipe serve control endpoints too: it would mix concerns and could break Docker clients.

## Consequences
- Both the GUI and the CLI depend on `wisp-ipc`. A protocol change is one commit across all crates (#2).

## Related
- Implemented by [#25](https://github.com/arellak/Wisp/issues/25). Related: [#4](https://github.com/arellak/Wisp/issues/4), [#8](https://github.com/arellak/Wisp/issues/8).
