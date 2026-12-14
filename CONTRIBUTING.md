# Contributing

**Security reports belong in the [private reporting channel](SECURITY.md).**
For public reports, remove credentials, private paths and identifying details.
Use synthetic examples instead of attaching a full diagnostics archive.

## Contributing on GitHub

Search for an existing issue before opening one. If you want to work on an
unclaimed issue, leave a comment describing your plan. Check for active claims
and linked blockers to avoid duplicating work. Maintainers can manage labels
and the roadmap. You do not need label permissions to contribute.

Open a pull request against `main` with the issue number, a summary of the
change and the checks you ran. Call out any checks you could not run. The
[shared agent instructions](AGENTS.md) cover automated contributors.

Every change starts from a GitHub issue. The roadmap issue [#1](https://github.com/arellak/Wisp/issues/1) lists all issues per milestone.

## Workflow

1. **Pick an issue.** Work in milestone order (M0 → M6) and check the issue's native **Blocked by** relationships and its *Dependencies* section first. Issues with an unresolved blocker or `status:needs-decision` are not ready (see [blocked work](AGENTS.md#blocked-work)).
2. **Read the context.** Linked ADRs in [`docs/adr`](docs/adr/README.md) are binding. If the issue contradicts an ADR, ask in the issue before coding.
3. **Claim it.** Comment with your name and branch. Claude and Codex also use their respective labels, `claimed:claude` and `claimed: codex`. Remove the label when the issue is closed or abandoned. When abandoning, comment what is left.
4. **Branch** (optional; Claude works on `main`): `<type>/<issue>-<short-slug>`, e.g. `feat/26-docker-relay`.
5. **Implement** with tests. `cargo xtask check` must pass before committing.
6. **Commit** with the convention below. One logical commit per issue, or per tightly coupled set of issues.
7. **Review in batches.** Commits are reviewed in batches of several issues once they land. Findings become follow-up commits or new issues, never silent rewrites of pushed history.
8. **Found something else?** Open a new issue instead of widening the scope, and add it to the roadmap.

The roadmap is synced with `cargo xtask roadmap-sync` (`--dry-run` to preview). Run it after closing, reopening or adding issues. Don't edit its checkboxes by hand. Each row ends its synced title with a hidden `<!--/title-->` marker; put manual notes after the marker.

## Labels

| Group | Labels |
|---|---|
| Type | `type:feature`, `type:bug`, `type:chore`, `type:docs`, `type:decision` (ADR), `type:question` (needs the owner), `type:problem` (known risk), `type:research` |
| Area | `area:engine`, `area:daemon`, `area:gui`, `area:cli`, `area:resources`, `area:platform`, `area:migration`, `area:infra` |
| Priority | `priority:P0` (MVP) … `priority:P3` (later) |
| Status | `status:needs-decision` |
| Agent claim | `claimed:claude`, `claimed: codex` |
| Other | `good-first-agent-task` |

New issues need one type, at least one area and one priority label, and the sections *Context*, *Scope / Tasks* (or *Impact / Mitigation* for problems), *Acceptance criteria* and *Dependencies*.

## Commit convention

[Conventional Commits](https://www.conventionalcommits.org/): `<type>(<scope>): <summary>` with types `feat`, `fix`, `chore`, `docs`, `refactor`, `test`, `perf` and scopes such as `core`, `ipc`, `platform`, `engine`, `daemon`, `cli`, `gui`, `agent`, `distro`, `xtask`, `installer`, `docs`.

The body explains what and why. The commit that completes an issue lists `Fixes #N`, one line per issue. Partial work uses `Refs GH-N` and states what remains.

```
feat(engine): relay Docker API from the wisp_engine pipe

Hijacked streams switch to raw copy after the upgrade response.

Fixes #26
```

## Code rules

- **No unnecessary comments.** Names and types explain the code; comment only a non-obvious *why*.
- **Trailing commas** wherever the language allows (rustfmt does this for multi-line Rust; write them in Slint, TOML arrays and JSON-like literals too). rustfmt leaves macro calls alone: a multi-line `assert_eq!(…)`, `format!(…)` or `warn!(…)` whose closing `)` sits on its own line needs the comma by hand. `cargo xtask check` fails without it; `cargo xtask commas --fix` adds the missing ones.
- **Errors:** `thiserror` in libraries, `anyhow` only in binaries and xtask. No `unwrap()`/`expect()` outside tests, except for invariants that cannot fail, with the reason in the `expect` message.
- **Unsafe:** denied workspace-wide. FFI modules that need it say `#![allow(unsafe_code)]` at the module top and keep the unsafe surface small.
- **Thin binaries:** `main.rs` wires things together; logic lives in library code that can be tested without a running engine or WSL.
- **GUI:** pages in `crates/wisp-gui/ui/pages/` only compose small reusable components from `ui/components/`; design tokens live in `ui/theme.slint`; state and logic live in Rust.
- **Cross-platform tooling:** repo tasks are `cargo xtask` subcommands, not shell or PowerShell scripts. Line endings are LF.
- **Platform code** sits behind the traits in `wisp-platform` (ADR-007). `cfg(windows)` outside that crate is limited to endpoint and process details.

## Checks

There is no hosted CI. Run the checks locally before committing:

- `cargo xtask check`: `cargo fmt --check`, the trailing-comma check (`cargo xtask commas`, below), `cargo clippy --workspace --all-targets -- -D warnings`, the same clippy for `wisp-agent` on `x86_64-unknown-linux-musl` (its Linux-only code), `cargo test --workspace`, `cargo deny check`.
- `cargo xtask bump`: releases the next version from the commit messages since the last tag. See *Versions and releases* in [AGENTS.md](AGENTS.md); 1.0.0 needs the owner's approval.
- `cargo xtask agent-acceptance`: runs `wisp-agent serve` from `dist/wisp-distro-<version>.tar.gz` in a throwaway `wisp-test-agent-*` distro and checks the engine, `daemon.json` validation, restarts and shutdown (#23, #31). Run it when touching the agent; build the distro first. WSL distros share one network namespace, so dockerd's firewall rules and `ip_forward` reach the user's other distros; `--isolated-network` runs the agent in a namespace of its own (and skips the image pulls).
- `cargo xtask check --integration`: also runs the WSL integration suite (#32). Run it when touching the engine, the relay, the platform backend or the distro.
- Dependencies changed: `cargo deny check` must pass. `cargo xtask check` skips it with a hint when cargo-deny is not installed; install it before committing dependency changes.
- When other agents build at the same time, use `cargo xtask check -j 2`.

## Third-party software

Wisp redistributes Moby, containerd, runc, the docker CLI, compose, buildx and docker-credential-helpers (Apache-2.0 / MIT) and Alpine packages. Every bundled binary is pinned with a SHA256 in a `versions.toml`. Notices are generated into `THIRD_PARTY_NOTICES.md` for releases. Never vendor Docker Desktop binaries or assets.

## License of contributions

Contributions are accepted under the project's license, GPL-3.0-or-later with the section 7(b) attribution term in [NOTICE](NOTICE). Do not add dependencies whose license is incompatible with GPL-3.0; `cargo deny check licenses` enforces the allow-list in `deny.toml`. The same allow-list will apply to Go modules once the HCS helper exists ([ADR-015](docs/adr/015-implementation-language.md)).
