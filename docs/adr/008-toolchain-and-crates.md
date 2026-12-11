# ADR-008: Rust toolchain and core crates (tokio, hyper, bollard, tracing, clap, serde)

- Status: Accepted (2026-12-11)
- Issue: [#9](https://github.com/arellak/Wisp/issues/9)

## Context
A shared baseline of the toolchain and core libraries keeps the crates consistent and the binaries small.

## Decision
- Toolchain:
  - Stable Rust, pinned in `rust-toolchain.toml` (currently 1.100), edition 2024.
  - Targets: `x86_64-pc-windows-msvc`, plus `x86_64-unknown-linux-musl` for `wisp-agent`.
- Core crates:
  - `tokio` (multi-thread only in wispd; `current_thread` where possible)
  - `hyper` 1.x + `hyper-util` (HTTP-aware relay)
  - `bollard` (Docker API client for the GUI, migration and metrics)
  - `serde` / `serde_json` / `toml`
  - `clap` (derive)
  - `tracing` + `tracing-subscriber` + `tracing-appender` (rolling files)
  - `thiserror` in libraries, `anyhow` only in binaries
  - `windows` crate (Win32: named pipes, job objects, tray) and `tray-icon`
  - `slint`
- Release profile: `lto = "thin"`, `codegen-units = 1`, `strip = true`, `panic = "abort"` for the agent. Binary size is tracked in #42.
- Linting: `clippy` with `-D warnings` and workspace lints (`unsafe_code = "deny"` except in clearly marked FFI modules, `unwrap_used = "warn"`). `rustfmt` runs with `style_edition = "2024"` on stable. Its default already puts trailing commas on vertical lists; `trailing_comma` and `imports_granularity` are unstable options, so they are not set. Multi-line macro arguments (`assert!`, `format!`), which rustfmt does not touch, get trailing commas by hand.
- Supply chain: `cargo-deny` for licenses and advisories.
- The musl cross-build of the agent uses `cargo-zigbuild` (Zig as linker), or is built inside the `wisp` distro. #22 decides which, and documents it.

- Go is not part of this baseline. It is allowed only for the HCS backend's helper process, with its own tooling rules ([ADR-015](015-implementation-language.md)).

## Alternatives considered
- `async-std` or `smol`: smaller, but bollard and hyper are tokio-native.
- `docker-api` instead of bollard: less maintained.

## Consequences
- Contributors need Zig (or WSL) to build the agent locally. This is documented in the README (#13).

## Related
- Implemented by [#13](https://github.com/arellak/Wisp/issues/13), [#16](https://github.com/arellak/Wisp/issues/16).
