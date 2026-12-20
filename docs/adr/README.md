# Architecture decision records

ADRs are binding. If an issue contradicts an ADR, ask in the issue before coding. New ADRs take the next number and link their GitHub issue.

| ADR | Title | Issue |
|---|---|---|
| [ADR-001](001-workspace-layout.md) | Cargo workspace layout and crate boundaries | #2 |
| [ADR-002](002-engine-runtime.md) | Engine runtime: dedicated WSL2 distro running upstream Moby | #3 |
| [ADR-003](003-process-model.md) | Process model: per-user wispd daemon with tray, on-demand GUI, wisp CLI | #4 |
| [ADR-004](004-gui-slint.md) | GUI toolkit: Slint | #5 |
| [ADR-005](005-control-ipc.md) | Control IPC: versioned JSON protocol over the \\.\pipe\wisp named pipe | #6 |
| [ADR-006](006-docker-endpoint.md) | Docker endpoint: own wisp_engine pipe and wisp docker context | #7 |
| [ADR-007](007-platform-abstraction.md) | Platform abstraction for a later macOS backend | #8 |
| [ADR-008](008-toolchain-and-crates.md) | Rust toolchain and core crates (tokio, hyper, bollard, tracing, clap, serde) | #9 |
| [ADR-009](009-resource-budget.md) | Resource budget and how we measure it | #10 |
| [ADR-010](010-distro-image.md) | Distro image: Alpine base, pinned upstream static Moby binaries, wisp-agent as supervisor | #19 |
| [ADR-011](011-transport.md) | Host-to-WSL transport for the Docker API | #17 |
| [ADR-012](012-resource-limits-and-reclaim.md) | Resource limits and memory reclaim | #33 |
| [ADR-013](013-vm-backend.md) | VM backend: WSL2 distro, own HCS VM, or both | #75 |
| ADR-014 | HCS access broker service (reserved, not yet written) | #79 |
| [ADR-015](015-implementation-language.md) | Implementation language: Rust, Go only for the HCS helper | #102 |
| [ADR-016](016-macos-backend.md) | macOS engine backend (proposed) | #70 |
| [ADR-017](017-containerd-image-store.md) | Opt-in containerd image store (deferred) | #230 |
| [ADR-018](018-fast-profile.md) | Experimental WSL profile and short tasks (proposed) | #310 |
