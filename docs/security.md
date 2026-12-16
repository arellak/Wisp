# Security review for a public Windows release

[GH-77](https://github.com/arellak/Wisp/issues/77) tracks this review. **Release review pending.**
This review covers the Windows WSL backend through `295b899` and IPC 1.10.
The [development checks](#development-review-on-12-december-2026) below are separate
from certification of the installer that will ship.

## Who can do what

| Actor | Assets and trust boundary |
| --- | --- |
| A process running as the signed-in user | It can use the control API, stop the engine, change settings and use Docker. Treat [Docker daemon access](https://docs.docker.com/engine/security/) as administrative access to the guest and to data exposed through mounts. A confirmation string helps prevent mistakes. It cannot authenticate the application that sent it. |
| Another local account or a remote client | It must have no access to either pipe. A predictable pipe name alone says nothing about who owns the server. |
| A browser or web page | Keep both APIs off TCP, including loopback. Published application ports are separate services with their own access policies. |
| An untrusted image or project | Treat image metadata, logs, archives, build inputs and container output as untrusted. Review host mounts, privileged options and Docker socket access before running a project. Other WSL distributions share VM resources. |
| A compromised distribution channel | Protect the installer, bundled CLI, engine image and update metadata. A checksum distributed with the artifact can detect corruption but cannot establish who published both. |

The release owner [accepted the signed-in account boundary](https://github.com/arellak/Wisp/issues/77#issuecomment-7660006636)
on 12 December 2026 for the per-user Windows app. The [process model](adr/003-process-model.md)
uses an unelevated daemon and a root agent inside the guest. All processes with the
user's authority share that trust, including editors and plugins. Keep untrusted tools
in a separate account or isolated environment. Revisit this decision for any privileged
service, remote listener or multi-user deployment.

## Development review on 12 December 2026

Codex reviewed the control paths and supporting evidence on Windows 11 x64. Keep the
release on hold until the candidate checks below are recorded.

| ID | Priority | Finding and disposition |
|---|---|---|
| 1 | Release blocker | The [public key](../release/update-key.pub) is a placeholder. [Packaging](../xtask/src/package/mod.rs#L73-L79) refuses it for production. Generate the offline key, embed its public half and verify the actual signed release and rollback. |
| 2 | Release blocker | A second Windows account, the final packaged programs and the migration and lifecycle scenarios below still need candidate evidence. The owner accepted same-account authority only. |
| 3 | Review coverage | The previous inventory omitted the explicit telemetry preference write. All 22 [methods](../crates/wisp-ipc/src/protocol.rs#L143-L166) now have entries below. The [daemon dispatch](../crates/wispd/src/daemon.rs#L216-L270) separates ordinary and explicit writes. The [write path](../crates/wispd/src/daemon.rs#L110-L131) serializes changes, preserves a prior opt-out on ordinary writes and validates before saving. |
| 4 | Deployment | [Reporting](../crates/wispd/src/telemetry.rs#L229-L280) uses a compile-time HTTPS destination, disables redirects and checks consent again before sending. The [receiver](../telemetry/receiver.py#L79-L145) validates a bounded report and stores counters. Confirm opt-out, retention and logging at every layer on the chosen service before enabling a release. |

We ran 70 focused tests from previously compiled local binaries. The engine control
and data handshake suites passed 11 tests, IPC framing, version and collision checks
passed 8, diagnostic bundles and redaction passed 17, migration settings passed 2,
update verification passed 30 and core secret handling passed 2. These binaries predate
the new telemetry method. The client calls in [GUI](../crates/wisp-gui/src/services/ipc.rs#L630),
[CLI](../crates/wisp-cli/src/config.rs#L209) and [config edit](../crates/wisp-cli/src/edit.rs#L112)
and the daemon test `only_an_explicit_action_can_change_reporting` were reviewed in source.

`cargo deny --offline --locked check` passed using the local advisory cache. Repeat with
fresh data on the candidate. The existing x64 development MSI matched its checksum and
CycloneDX application digest. All 11 staged file hashes matched the inventory. This
compares the staging directory and existing artifacts only. Repeat against a fresh
administrative extraction of the final MSI.

## Development candidate checks on 13 December 2026

Claude ran these on Windows 11 x64 against the x64 MSI built from the clean tree at
`c266aa3` (SHA256 `f6265f6a8b5191dc5e6d52efba045a403da07e8b6b9b03cdb4ea4c77616a0c2f`). The
update key is still the placeholder, so this is not the release candidate. Repeat the
inventory and migration checks on it.

| Check | Result |
| --- | --- |
| Inventory | A fresh `msiexec /a` extraction has the same 12 files as `Wisp-0.1.0-x64.cdx.json`, every SHA256 equal. The top-level digest equals the MSI. Compose, Buildx and wincred equal their pins in `cli/versions.toml`; `docker.exe` equals the member of the pinned `docker-cli_29.10.2.zip`. |
| `cargo deny check` | `advisories ok, bans ok, licenses ok, sources ok` with advisory data fetched the same day. |
| Methods | Each of the 22 methods has a daemon or wire test. Added `the_version_is_this_wispd_s_own`, `disk_methods_need_the_wsl_engine_and_leave_it_alone` and `update_methods_need_the_update_service` (now all four update methods). Service-level tests cover disk and update behaviour (`crates/wispd/src/disk/tests.rs`, `crates/wispd/src/update/tests.rs`). |
| Update refusal | `only_the_installed_wispd_of_a_normal_instance_may_update` covers a custom `WISP_HOME`, each test-instance flag, a moved or missing exe and a path that only differs by `..`. |
| Pipes, same account | `control_and_docker_pipes_remain_private_across_accepts` asserts owner and protected DACL for the current user on both pipes. `an_occupied_optional_pipe_keeps_its_original_server` and `a_zero_byte_message_is_eof_and_a_second_server_is_refused` cover collisions. wispd binds `docker_engine` once at startup, so it never takes the name over later. The second-account check remains. |
| Migration and diagnostics | [`secrets_check.py`](../tests/integration/README.md#migration-and-diagnostics-secrets) plants random synthetic secrets in a container's environment, a volume file, a registry login, a client proxy and a Docker Desktop proxy. It runs a preview, a JSON preview, a copy killed mid-volume, its resume, a missing source and `wisp diag`. No secret appeared in any CLI output, either wispd log, the migration state or the diagnostics zip. The migrated proxy is kept, as intended, in the target's `config.toml` only, and the bundle's copy is redacted. The check found [GH-279](https://github.com/arellak/Wisp/issues/279), fixed in `57240ab`. |

## Evidence and remaining checks

| Area | Evidence in the tree | Required before sign-off |
| --- | --- | --- |
| Local pipes | [Windows pipe creation](../crates/wisp-ipc/src/win32.rs) sets a current-user descriptor, rejects remote clients and requests the first instance. The [control client](../crates/wisp-ipc/src/transport/pipe.rs) checks the owner. | Pending the second-account check from [GH-25](https://github.com/arellak/Wisp/issues/25) for both endpoints. Record the effective [Windows access rights](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights) and client ownership checks for each. |
| Name collisions | [Docker pipe tests](../crates/wisp-ipc/src/docker_pipe.rs) cover an occupied optional pipe and a second server. [ADR-006](adr/006-docker-endpoint.md) makes the default listener opt-in. | Recheck refusal when occupied, continued service on Wisp's own pipe and no automatic takeover after the other server exits. Use disposable names. |
| Daemon | [IPC protocol](ipc.md), [typed methods](../crates/wisp-ipc/src/protocol.rs) and [frame limit](../crates/wisp-ipc/src/codec.rs). | Pending the per-method review below. Include subscriptions and both GUI and CLI clients. |
| Root agent | [ADR-011](adr/011-transport.md) separates control and Docker streams. [Data handshake tests](../crates/wisp-agent/src/data_preamble.rs) cover token checks. | Verify host peer restrictions, per-start credentials, stream limits, fallback behavior, and cleanup on disconnect for both transports. No secret material in traces. |
| Migration and diagnostics | [Migration notes](../crates/wisp-migrate/src/notes.rs) describe credential helpers. [Settings tests](../crates/wisp-migrate/src/settings.rs) cover proxy credentials. [Bundle tests](../crates/wisp-doctor/src/bundle.rs) check redacted output. | Use synthetic values in Docker config, [credential stores](https://docs.docker.com/reference/cli/docker/login/), proxy settings and errors. Check success, failure and cancellation. No auth values or helper output in previews, logs or exported archives. Review the archive before sharing. |
| Updates and signing | The [owner decision](https://github.com/arellak/Wisp/issues/56) permits unsigned private builds. The [updater](../crates/wisp-update/src/releases.rs) accepts a manifest only with an ed25519 signature from the [committed key](../release/update-key.pub) and only for HTTPS assets of `arellak/Wisp` releases, with a [redirect policy](../crates/wisp-update/src/source.rs) per hop and size limits. It checks the MSI's SHA256 and size before the offer and [again before msiexec](../crates/wisp-update/src/install.rs). Tamper tests cover the manifest, the signature, a foreign key, a foreign URL and the MSI. A newer version only is offered, so a replayed older manifest does nothing. The engine's first start after an update must pass, or the earlier version is offered ([rollback](install.md#automatic-updates)). | Run the update from one real release to the next on a test VM ([install.md](install.md#manual-test-plan-needs-the-owners-go-ahead)). Confirm the real key replaced the placeholder (`cargo xtask package` refuses it) and that the secret key never entered the repository. Review [freeze and rollback protection](https://theupdateframework.io/docs/security/): a withheld manifest is not detected, and a downgrade trusts the tagged older release. Signing remains required for any future SYSTEM broker. |
| Supply chain | Pins for [CLI](../cli/versions.toml), [distro](../distro/versions.toml) and [installer tooling](../installer/versions.toml), plus [Cargo policy](../deny.toml). | Reconcile every shipped file with its source and SHA256 for each architecture. Attach the release's `cargo deny check` results and a software bill of materials covering Rust, the Linux packages, engine, CLI and plugins. Candidate evidence is pending. See [release inventory](#release-inventory). |

### Registry login evidence

The [private registry test](../tests/integration/README.md#private-registry-login)
exercises the GUI login and logout callbacks with a synthetic account. It checks
that the saved Docker config contains only the helper route for the login, the
CLI can pull the private image, and logout removes that access. The test checks
the success message and the failed pull for leaks. Check daemon logs separately.
This covers the registry flow only. Migration, exported diagnostics and the
second-account checks still require release-candidate evidence.

## Release inventory

`cargo xtask package` writes a [CycloneDX 1.6 JSON](https://cyclonedx.org/docs/1.6/json/)
file named `Wisp-<version>-<arch>.cdx.json` next to the MSI. Match the top-level
application hash to the MSI and compare the file hashes with an administrative
extraction. The component list reuses the notice inputs for bundled programs, the
Alpine package database and the Rust runtime dependency graph for both targets.
The distro archive is hashed as one staged file. Packages inside it are inventoried
by name and version. The inventory does not enumerate transitive Go modules inside
upstream binaries. Regenerate it if the MSI changes after packaging.

For a [two-architecture release](install.md#publishing-x64-and-arm64-together), verify
the signature on the shared manifest and compare each entry's filename, byte count and
SHA256 with its own native MSI and inventory. The signing tool uses the supplied
architecture and package path. It does not inspect the MSI's internal architecture
or establish which update key was compiled into it. Confirm both from the native
build records before signing.

## Checks to record on the candidate

1. On a disposable Windows machine, start Wisp as a standard user. Confirm that user can
   connect to `\\.\pipe\wisp-<sid>` and `\\.\pipe\wisp_engine`. A second standard
   account must be denied on both original endpoints. Record the OS build, account roles,
   effective permissions and results without publishing SIDs or credentials.
2. Compare the method list in the candidate with the table below. Record the test and
   result for each method. Invalid input must leave unrelated state and files intact.

   | Methods | Check |
   | --- | --- |
   | `get_state`, `get_version`, `get_engine_versions`, `get_stats`, `get_metrics`, `disk_usage` | Bound responses, report unavailable state accurately and exclude secrets. |
   | Subscriptions for `engine_state`, `log`, `oom`, `show_gui`, `metrics`, `update` | Check topic version compatibility, disconnect cleanup, stream bounds and redaction. |
   | `get_config`, `set_config` | Verify validation before persistence and safe errors on rejected changes. Review sensitive fields returned to clients. |
   | `set_config_with_telemetry` | Opt out through the installer, CLI and GUI. Check that ordinary settings writes preserve the choice and a pending sample is discarded. Confirm explicit re-enabling and persistence across restart. |
   | `start_engine`, `stop_engine`, `restart_engine`, `shutdown` | Verify allowed transitions, overlapping requests and failure recovery. |
   | `fast_task` | Require an isolated profile, local image ID and bounded request. Review export recovery, fresh mounts, credentials, seccomp, private cgroups, output limits, cancellation and cleanup. Keep `run` and `run_prepared` offline. For [`run_peer`](fast.md#one-private-tcp-peer), verify the selected service is trusted, the relay targets only that private loopback port, and each namespace is single-use. Check denial of other ports and shutdown of active connections. |
   | `reset_engine`, `purge_engine`, `disk_trim`, `disk_compact` | Check ownership and lifecycle guards on disposable data only. Require the exact confirmation for reset and purge. |
   | `show_gui` | Verify the page selection and bundled executable path. |
   | `get_update`, `check_update`, `install_update`, `downgrade_update` | Verify that only a verified, offered version installs, that running containers need consent and that a test instance or a moved wispd refuses. No msiexec without a matching SHA256. |

3. Record the commit, platform, artifact hashes, reviewer, results and unresolved findings
   in GH-77. Link each finding to its own issue or an existing report. Keep real secrets
   and personal data out of reports. **No open high-severity finding may remain at the
   first public release.** Repeat affected checks after fixes.
