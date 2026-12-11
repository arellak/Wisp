# ADR-015: Implementation language: Rust, Go only for the HCS helper

- Status: Accepted (2026-12-11). Decided by the owner.
- Issue: [#102](https://github.com/arellak/Wisp/issues/102)

## Context

Wisp is written in Rust (ADR-008). The owner reviewed whether the backend should move to Go before more is built:

- Most of the container ecosystem on Windows is Go:
  - Microsoft's `hcsshim` and `go-winio`
  - the official Docker SDK
  - containerd's client
  - the gVisor netstack (used by gvproxy)
  - Hyperbutler (Apache-2.0), the HCS prior art in ADR-013
- Rust has `bollard` and the `windows` crate. HCS, user-mode networking and containerd need lower-level work of our own.
- Memory: a Go daemon might use some 20 MB more than the Rust one. That is small next to the VM and the engine, which dominate Wisp's footprint (ADR-009).
- The WSL2 backend (M1, M2) is largely written and tested in Rust:
  - relay, idle stop, resources, metrics, disk, tray, autostart
  - CLI, migration, doctor
  - the agent
- The GUI stays Slint in either case (ADR-004), so a Go backend would mean two languages anyway.

Where Go wins is the opt-in HCS backend (ADR-013, #80):
- `hcsshim` encodes HCS's compute-system documents, which are only partly documented, and is maintained by Microsoft.
- Hyperbutler's broker and VM code is Go.
- gvproxy is one candidate for the user-mode network stack (ADR-013's follow-up 5).

## Decision

1. **Rust stays the language of every component in the WSL2 MVP:**
   - `wispd`, `wisp`, `wisp-gui`
   - `wisp-agent`
   - the libraries in `crates/`

   There is no backend rewrite.
2. **Go is allowed for the HCS backend's host-side helper only.** That helper is the VM lifecycle and access broker of #79 and #80. It is built on `hcsshim`, and it may reuse Hyperbutler code with its Apache-2.0 notices kept (Apache-2.0 code may be combined into GPL-3.0 work). Whether the user-mode network sidecar is Go (gvproxy) or Rust (`smoltcp`) is decided in its own issue, as ADR-013 planned. Go is allowed there too.
3. **Go code runs in separate processes, never linked into a Rust binary.** No cgo and no FFI between the runtimes.
   - `wisp-platform`'s `hcs` backend implements `EngineHost` (ADR-007) and talks to the helper over a typed, versioned JSON protocol on a named pipe, with the same rules as ADR-005: a version handshake and typed errors.
   - The helper's verbs are fixed by ADR-014.
4. **Tooling for the first Go component** comes with that component's issue, under the same rules as the Rust side:
   - **Toolchain:** pinned through the `toolchain` line in `go.mod`, or a SHA256-verified download into `.cache/`.
   - **Build:** `cargo xtask` builds it reproducibly (`-trimpath`, `-buildvcs=false`, `CGO_ENABLED=0`).
   - **Checks:** `cargo xtask check` runs `gofmt -l`, `go vet` and `go test`. It also runs `govulncheck` and a license allow-list check that matches `deny.toml`.
   - **Notices:** Go module licenses go into `THIRD_PARTY_NOTICES`.
   - **Memory:** the helper sets `GOMEMLIMIT`, and #42 measures it against ADR-009.

## Alternatives considered

- **Rewrite the backend in Go now; keep the Slint GUI in Rust.** Better ecosystem reuse for HCS, networking and the Docker SDK. Rejected:
  - it rewrites most of M1 and M2, which is tested and working;
  - the GUI keeps Rust in the project anyway;
  - the memory difference is negligible;
  - the MVP runs on WSL2, where Go's main advantage (HCS) does not apply.
- **Rust everywhere, including HCS through the `windows` crate.** The ADR-013 spike booted a VM this way, so it is feasible. Not chosen for the HCS backend: we would have to maintain HCS's schema and its quirks ourselves and could not reuse Hyperbutler. Revisit it if #80 shows that the helper's HCS surface is small.
- **Link Go into wispd via cgo.** Rejected: two runtimes and garbage collectors in one process, a harder build, and the helper runs with different privileges anyway (ADR-014).

## Consequences

- Nothing changes for the MVP. Contributors need only the Rust toolchain until the HCS backend starts.
- From the HCS backend on, contributors to that part need Go as well. The process boundary is the IPC protocol, so each side can be tested alone.
- The privileged broker is a small Go program on top of Microsoft-maintained code. That keeps the LPE surface reviewable (#77).
- Re-decide if HCS becomes the default backend (ADR-013, step 5) and the Go side grows beyond VM lifecycle, access brokering and networking.

## Related

- ADR-004 (Slint), ADR-005 (control IPC), ADR-007 (platform abstraction), ADR-008 (toolchain), ADR-009 (budget), ADR-013 (VM backend), ADR-014 (HCS broker, [#79](https://github.com/arellak/Wisp/issues/79))
- [#80](https://github.com/arellak/Wisp/issues/80): HCS dedicated-VM backend
