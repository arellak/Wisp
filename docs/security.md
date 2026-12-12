# Security review for a public Windows release

[GH-77](https://github.com/arellak/Wisp/issues/77) tracks this review. **Release review pending.**
This inventory covers the WSL backend at `793d7dd`. Source references identify controls to
check again against the release candidate. They do not certify a binary or a test run.

## Who can do what

| Actor | Assets and trust boundary |
| --- | --- |
| A process running as the signed-in user | It can use the control API, stop the engine, change settings and use Docker. Treat [Docker daemon access](https://docs.docker.com/engine/security/) as administrative access to the guest and to data exposed through mounts. A confirmation string helps prevent mistakes. It cannot authenticate the application that sent it. |
| Another local account or a remote client | It must have no access to either pipe. A predictable pipe name alone says nothing about who owns the server. |
| A browser or web page | Keep both APIs off TCP, including loopback. Published application ports are separate services with their own access policies. |
| An untrusted image or project | Treat image metadata, logs, archives, build inputs and container output as untrusted. Review host mounts, privileged options and Docker socket access before running a project. Other WSL distributions share VM resources. |
| A compromised distribution channel | Protect the installer, bundled CLI, engine image and update metadata. A checksum distributed with the artifact can detect corruption but cannot establish who published both. |

The intended boundary is the Windows account. The [process model](adr/003-process-model.md)
uses an unelevated daemon and a root agent inside the guest. The release owner still needs
to accept the same-account authority above or narrow it before public distribution.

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
   | `get_state`, `get_version`, `get_engine_versions`, `get_stats`, `get_metrics`, `disk_usage`, subscriptions | Bound responses and streams, release resources on disconnect, exclude secrets. |
   | `get_config`, `set_config` | Verify validation before persistence and safe errors on rejected changes. Review sensitive fields returned to clients. |
   | `start_engine`, `stop_engine`, `restart_engine`, `shutdown` | Verify allowed transitions, overlapping requests and failure recovery. |
   | `reset_engine`, `purge_engine`, `disk_trim`, `disk_compact` | Check ownership and lifecycle guards on disposable data only. Require the exact confirmation for reset and purge. |
   | `show_gui` | Verify the page selection and bundled executable path. |
   | `get_update`, `check_update`, `install_update`, `downgrade_update` | Verify that only a verified, offered version installs, that running containers need consent and that a test instance or a moved wispd refuses. No msiexec without a matching SHA256. |

3. Record the commit, platform, artifact hashes, reviewer, results and unresolved findings
   in GH-77. Link each finding to its own issue or an existing report. Keep real secrets
   and personal data out of reports. **No open high-severity finding may remain at the
   first public release.** Repeat affected checks after fixes.
