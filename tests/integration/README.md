# Windows integration suite

On a Windows host with WSL 2, build the native distro and fetch the matching Docker CLI
and plugins with `cargo xtask build-distro` and `cargo xtask fetch-cli`. Run
`cargo xtask check --integration -j 2` when no other engine experiments are running.
The suite pulls public images. The distros have separate data and share the WSL VM
and networking with other distros. Do not run during another engine's migration.

The integration step runs two ignored tests serially in the existing test binaries.
The first checks installation, shutdown and upgrade with a persistent named volume.
The second uses a private Docker pipe and configuration to check lazy installation,
host aliases, parallel API calls, a published TCP port, hello-world, Unicode and spaced
bind paths, stdin, exec, TTY output, logs, build, Compose and a 512 MiB save/load.
The bind checks cover the four [path translation fields](../../docs/research/path-translation.md):
short binds, structured mounts, inline local driver options and named local volumes.
They check read-only behavior, write-back and a relative Compose file mount. The build
captures both explicit `--add-host` aliases during a BuildKit `RUN` and compares them
with the automatically injected runtime addresses. This tests the documented build
workaround. It does not establish automatic DNS resolution during builds.

The longer standalone relay benchmark still runs both transports and a 1 GiB image.
Both the runner and the standalone relay use `dist` on x64 and `dist/arm64` on
[ARM64](../../docs/arm64.md#native-integration-checks). For a standalone relay run,
`WISP_TEST_DIST` can point directly at an alternate directory containing `bin` and
`cli-plugins`. The integration runner always selects and validates its native bundle.

- Set `WISP_TEST_DISTRO_TARBALL` to override the bundled archive.
- Set `WISP_TEST_PORT_MATRIX` to the actual mode (`nat` or `mirrored`) for the full
  TCP/UDP and IPv4/IPv6 matrix, including wildcard publishes, instead of loopback TCP.
  The matrix requires a matching `wslinfo --networking-mode` result in the test distro.
- Set `WISP_TEST_GPU=1` on a machine with an NVIDIA GPU and its Windows driver to check
  [GPU access](../../docs/guide/gpu.md): the discovered CDI device, `nvidia-smi` through
  `--gpus all` and no `/dev/dxg` without a request. It pulls `ubuntu:24.04`.
- Set `WISP_TEST_HOST_HTTP_PORT` to an already allowed test port for the additional
  [Windows host HTTP check](../../docs/config.md#hostdockerinternal). The fixture
  records the active mode from the guest's `wslinfo` even on an HTTP-only run.
  Use `0` to let Windows choose a free port. An invalid port fails the HTTP check.
  With `0`, only a firewall rule for the test executable lets the request in. Cargo
  rebuilds that executable under a new hashed path, so Windows asks again after a
  rebuild. A dismissed prompt leaves a Block rule, and the check then times out. A
  fixed port with a port-based inbound rule avoids this.

The integration runner reports host aliases, published ports and the optional HTTP
check independently. If the alias listing fails, the port probes still run. The HTTP
check reads a fresh listing before binding its listener, even if a matrix cell failed.
Any failed check fails the combined result.

The runner creates a separate random directory and distro name per case. Each test
signals completion in its scratch directory so an empty test filter cannot pass.
The relay fixture puts its daemon and each Docker CLI invocation in a private Windows
job. Closing the job on timeout or test process exit stops descendants too, including
plugins holding redirected pipes. The interactive CLI still inherits the console.
The outer runner checks for its own registration after the test process exits, including
on failure or Ctrl+C. Cleanup errors report the exact name and path. Never unregister
another run's distro. Record the integration step time separately from compilation and
the local checks. Native interactive terminal verification is tracked in GH-89.

Reference run on 13 December 2026, Windows 11 x64 in NAT mode with a fresh distro: the
integration step took 132 s, install and first start 17.6 s, the start after the upgrade
2.4 s and the 512 MiB save and load 12.9 s and 6.5 s. No `wisp-test-*` distro was left.

## Offline bind, exec and terminal checks

Use a trusted Linux root filesystem tar (optionally gzip compressed) for the
engine architecture. Set `WISP_TEST_OFFLINE_ROOTFS` to its absolute path and
`WISP_TEST_OFFLINE_SHA256` to its expected 64-digit SHA256. These fixtures
check the bytes before launching a daemon and import them locally. Each wraps
the agent in a private network namespace in a temporary copy of the distro.
Only one scenario should run at a time. Leave the login, reset and port
scenario variables unset.

Set `WISP_TEST_ISOLATED_NETWORK=1` to require isolation. The standalone
idle and standard relay checks then fail before launching a daemon if
the offline fixture is missing. Both wait for the daemon to exit and
verify that the temporary distribution has been unregistered.

- For [lazy start and idle shutdown](../../docs/research/ide-polling.md), set
  `WISP_TEST_DISTRO_TARBALL` to the standard guest archive and `WISP_TEST_DIST`
  to the matching directory containing `bin/docker.exe`. Run
  `cargo test -p wispd --test lazy_idle_wsl lazy_start_and_idle_shutdown -- --exact --ignored --nocapture`.
  The test checks the three-run warm median, 20 clients sharing one launch,
  GET and HEAD pings across idle shutdown, live and restarting containers,
  and a passive event stream. It uses a 15-second idle timeout and a 2 GiB
  guest limit. Allow a few minutes on an otherwise quiet host. The first
  measurement includes registration and startup. The warm median excludes it.
- For the relay, use the pinned Alpine minirootfs or an equivalent image with
  BusyBox. Set `WISP_TEST_DISTRO_TARBALL` to the distro bundle and point
  `WISP_TEST_DIST` at the matching CLI and plugin bundle. Run
  `cargo test -p wispd docker_cli_through_the_relay_on_both_transports -- --ignored --nocapture`.
  The offline case checks parallel pings, Windows bind paths, stdin, log cancellation,
  exec, TTY output, a relative Compose mount and the BuildKit host aliases.
  Set `WISP_TEST_OFFLINE_TRANSFER=1` to also build a 512 MiB image, save it,
  remove it and verify that the reloaded image has the original ID. Both 512 MiB
  cases also compare [dockerd's PID and process start ticks](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html)
  before and after the workload to detect a restart between successful API calls.
  The private network has no route to Windows. For this offline alias check
  only, the temporary daemon config pins the gateway to `192.0.2.1`. Both
  the build and runtime mappings must match it. This does not test discovery
  or reachability of the Windows HTTP server.
  The full integration suite still requires
  a networked test host and ignores the offline override.
- For Compose shutdown under file watch pressure, use the same Alpine rootfs
  and CLI as the relay test. Run
  `cargo test -p wispd --test relay_wsl compose_stop_under_windows_watch_pressure -- --exact --ignored --nocapture`.
  To exercise a packaged build, set `WISP_TEST_MSI_BIN` to its extracted
  `bin` directory. The test uses that directory's daemon, guest and Docker tools.
  Two services handle SIGTERM and share five Windows binds with over 20,000
  directories. Stop runs six seconds after Compose returns. To check for
  delayed descriptor exhaustion, set `WISP_TEST_WATCH_HOLD_SECONDS` to a
  value from 6 to 180. Compare the reported timings separately from the
  coverage assertion, which requires the agent's partial watch warning.
- For the GUI, include the terminal tools below in the root filesystem.
  Leave `WISP_TEST_TTY_IMAGE` unset and run the same GUI command as below.

### Interpreting BuildKit health messages

The pinned Moby 29.10.2 embeds BuildKit v0.35.2. Its
[session monitor](https://github.com/moby/buildkit/blob/v0.35.2/session/grpc.go)
checks each build connection every five seconds by default. After a client
disconnects, gRPC may try to reopen that single-use connection. Two consecutive
failed checks close the session. wispd names this case a BuildKit session
failure and logs it at debug level (GH-290): `WISP_LOG=debug` shows it.

On Windows 11 x64 with WSL 3.0.5.0, a short offline Alpine build reproduced
the messages without a save or load. Closing a separate upgraded `/session`
connection directly on the guest's Docker socket reproduced the same warning
and error five seconds apart. The daemon PID and start ticks were unchanged
and `docker ps` still worked after each case. See [GH-32](https://github.com/arellak/Wisp/issues/32).

`python -I tests/integration/buildkit_health.py` compares the count per build
through the relay and inside the distro without it. On 13 December 2026, at
the working tree after 0f00495, it counted 12 entries for three builds on each
path. Each build opened two sessions, and each session logged one warning and
one fatal error after the client closed it. That is upstream behaviour and does
not come from the relay. The script needs the Linux buildx v0.39.1 binary in
`.cache/buildx-0.39.1-linux/docker-buildx`, verified against the release's
`checksums.txt`.

Check the build exit code, restored image ID and daemon identity. A failed
build, a changed identity or an unresponsive API still needs investigation
even if the log also reports a session disconnect.

## Windows console relay (GH-89)

This is a manual check. In a real Windows Terminal or conhost window, set up
the offline relay variables and pinned Alpine image above. In PowerShell, run

```powershell
$env:WISP_TEST_CONSOLE = '1'
try {
    cargo test -p wispd docker_cli_through_the_relay_on_both_transports -- --ignored --nocapture --test-threads=1
} finally {
    Remove-Item Env:WISP_TEST_CONSOLE
}
```

The check uses the temporary Docker configuration and test pipe. It replaces
the offline workload with an interactive `docker run -it` session. Do not pipe
or redirect the test. Allow up to three minutes from the start of the session.

1. Wait for the initial rows and columns. Resize the window and leave it at
   the new size until the next prompt. Verify the values change as expected.
2. Press Ctrl+C once. Wait for the interrupt acknowledgement from inside Linux.
3. Press Ctrl+P then Ctrl+Q to detach. The fixture uses a separate exec to
   read both sizes and the interrupt marker from the still-running container.
   It then removes the container and tears down its disposable engine.
4. Record the commit, Windows and WSL versions, console, reported sizes,
   acknowledgement and detach result in GH-89. Repeat in the other console.
   An automated check of the record parser alone does not verify a console.

Check the GUI launcher separately on an installed test machine. Use **Open
terminal** on a running test container. Verify the named Windows Terminal tab
opens into that container. Repeat on a host without Windows Terminal for the
conhost fallback. Exit the shell and verify the container remains running.

## Private registry login

Run this opt-in check only with a disposable engine and a private registry
inside its isolated network namespace. The test uses the real bundled wincred
helper. It refuses to replace an existing login and uses a temporary Docker config.

1. Choose a fresh pipe named `wisp-test-registry-<random hex>` and an unused
   port from 49152 through 65535. Set `WISP_TEST_REGISTRY_PIPE` and
   `WISP_TEST_REGISTRY_PORT` accordingly. Set `WISP_TEST_DIST` to the absolute
   path of the CLI bundle containing `bin`.
2. Run the test daemon with that Docker pipe, a separate control endpoint,
   a temporary home and a disposable distro. Inside the private network namespace,
   bring up loopback and serve a Registry v2 instance at `127.0.0.1:<port>`
   with htpasswd authentication. Use only the synthetic account `wisp-test`
   and password `wisp-test-fixture-only`. Keep the registry off the host network.
3. In the disposable engine, tag a tiny local image as
   `127.0.0.1:<port>/wisp-fixture:test`. The test pushes and removes this tag
   before pulling it again. Do not use any existing registry or image.
4. Run `cargo test -p wisp-gui --lib gui_login_allows_private_cli_pull_until_logout -- --ignored --test-threads=1`.
   Confirm the CLI pull works after GUI login and fails for lack of credentials
   after GUI logout. Check the daemon logs for the fixture password and encoded
   login. Neither should occur.
5. On every exit, stop the disposable registry and daemon, unregister only
   the test distro, and remove the temporary home. If the test was interrupted,
   check the temporary wincred entry for that exact address.

### Scripted fixture

`tests/integration/engine_fixture.py` automates steps 1 to 3 and 5. Build first with
`cargo build -p wispd -p wisp-cli` and `cargo xtask build-distro`. Then pass each test
command as an argument:

```text
python -I tests/integration/engine_fixture.py ^
  "cargo test -j 1 -p wisp-gui --lib gui_login_allows_private_cli_pull_until_logout -- --ignored --test-threads=1" ^
  "cargo test -j 1 -p wisp-gui --test volume_archive live_clone_and_empty_against_a_disposable_engine -- --ignored" ^
  "cargo test -j 1 -p wisp-gui --lib live_builders_history_and_trace_against_a_disposable_engine -- --ignored"
```

The fixture uses a throwaway online engine to pull `registry:2.8.3`, `busybox:1.37` and
`httpd:2.4-alpine`, the last only for the htpasswd line, then unregisters it. It then
starts the isolated engine and loads the images. Each command gets `WISP_TEST_ENGINE_PIPE`,
the registry variables, `WISP_TEST_DIST` and a temporary `BUILDX_CONFIG`. The volume test
(GH-226) imports, clones and empties volumes, and checks the in-use refusal. The Buildx test
(GH-229) lists builders, builds offline and exports the trace. At the end, the fixture checks
the daemon log for the fixture secret and unregisters both distros.

Add `"cargo test -j 1 -p wisp-gui --lib live_unc_backup_and_restore_against_a_disposable_engine -- --ignored"`
for GH-233. It runs a scheduled export to the loopback admin share of a temporary folder
(`\\localhost\<drive>$\...`) and restores it into a new volume. This needs a Windows
account that can open its own admin share.

For GH-228, add `"cargo test -j 1 -p wisp-gui --lib live_toolboxes_against_a_disposable_engine -- --ignored"`.
For GH-237, set `WISP_TEST_EXTRA_IMAGES=mcp/time` and `WISP_TEST_MCP_IMAGE=mcp/time` and add
`"cargo test -j 1 -p wisp-cli --lib live_mcp_server_answers_a_client_under_the_launch_flags -- --ignored"`.
The fixture pulls the extra images in its online engine and loads them into the isolated one.

For GH-236, run `python -I tests/integration/engine_fixture.py --ollama "cargo test -j 1 -p wisp-gui --lib live_model_lifecycle_against_a_disposable_runner -- --ignored"`.
The fixture refuses to start if anything already listens on `127.0.0.1:11434`. Otherwise it
starts a disposable online engine that publishes `ollama/ollama:0.40.22` (override it with
`WISP_TEST_OLLAMA_IMAGE`) on Windows loopback. The test downloads `smollm:135m` (about
90 MB), runs a CPU-only prompt, unloads the model and removes it.

## Migration and diagnostics secrets

For GH-77, `python -I tests/integration/secrets_check.py` starts a source and a target
engine (`wisp-test-secsrc-*`, `wisp-test-secdst-*`) and plants random synthetic secrets on
the source and in a temporary `DOCKER_CONFIG`. Docker Desktop's settings and `daemon.json`
are passed as files, so nothing of yours is read. It previews, copies, kills one copy
mid-volume, resumes it, runs a failing source and `wisp diag`, then scans every output,
both wispd logs, the target's Wisp files and the diagnostics zip. Needs `cargo build -p
wispd -p wisp-cli` and `cargo xtask build-distro`, network access for `busybox:1.37`, and
about 1 GB of free memory per engine. Both distros are unregistered on exit.

## Move a stopped engine and upgrade it

Build the current CLI with `cargo build -p wisp-cli`. Set `WISP_TEST_MOVE_CLI` to
the absolute path of the resulting `wisp.exe` and `WISP_TEST_DISTRO_TARBALL` to
the distro bundle. Run
`cargo test -p wisp-platform move_engine_disk_then_upgrade -- --ignored --nocapture`.
This separate acceptance case requires WSL with `--manage --compact`. It runs the
agent in a private network namespace and detaches only the stopped test disk.
It moves the disk from the Windows temporary directory into a temporary directory
under the crate. Use a checkout on a different drive to exercise a cross-drive move.
The test checks the registration, location record, upgrade, Docker API and named
volume data after reopening the engine.

## Embedded GUI terminal

On an isolated WSL test host, set `WISP_TEST_DISTRO_TARBALL` and `WISP_TEST_WISPD`
to absolute paths to the distro bundle and daemon. For a networked run set `WISP_TEST_TTY_IMAGE` to a
trusted, publicly pullable `repository@sha256:<digest>` containing sh, sleep, stty,
Vim, GNU less, htop, C.UTF-8 and xterm-256color terminfo, with no custom entrypoint.
Run `cargo test -p wisp-gui full_screen_exec_and_resize -- --ignored --test-threads=1`.
The test uses a disposable distro and the GUI callbacks to check the remote PTY size,
UTF-8, full-screen programs and restoration of the shell screen after each exit.
It resizes the software window and checks the new grid against `stty size`.
Set `WISP_GUI_SNAPSHOT_DIR` to an empty test directory to save BMP frames of
each program for visual review.
