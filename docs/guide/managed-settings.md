# Manage Wisp settings on Windows

Administrators can set these DWORD values under
`HKEY_LOCAL_MACHINE\SOFTWARE\Policies\Wisp`. Use 1 to enforce a restriction.
Use 0 or remove the value to release it. Leave write access with administrators.

| Value | Effect when enabled |
|---|---|
| `DisableTelemetry` | Forces performance reporting off, including on first run. |
| `DisableDefaultPipe` | Prevents Wisp from serving the default Docker pipe. The private Wisp pipe remains available. |
| `RequireDedicatedVM` | Prevents daemon startup. Wisp currently supports shared WSL only. |
| `DisableUpdateChecks` | Forces **Check for updates** off. Deploy new versions yourself, for example with the MSI. |
| `DisableWslBridge` | wispd does not serve `\\.\pipe\wisp_engine_wsl`, so the [WSL bridge](faq.md) cannot reach the engine. |
| `DisableTools` | Turns off the **Tools** page (extensions, local models, MCP servers) and `wisp mcp`. |
| `DisableRemoteBackups` | Scheduled volume backups may only go to local folders, not network shares. A saved remote plan stops running. |
| `DenyPrivilegedContainers` | Refuses `--privileged`, privileged `docker exec`, `--cap-add ALL` or `SYS_ADMIN` (also for Swarm services), and `seccomp` or `apparmor` set to `unconfined`. |
| `DenyHostNamespaces` | Refuses `--network host`, `--pid host`, `--ipc host`, `--uts host`, `--userns host`, `--cgroupns host` and Swarm services on the `host` network. |
| `DenyEngineSocketMounts` | Refuses bind mounts, and `o=bind` volumes, of the engine's Docker or containerd socket or any folder above it, such as `/var/run` or `/`. |

The three `Deny…` values check new requests at Wisp's Docker pipes. Docker reports a
refused request as `Error response from daemon: … is turned off by your administrator's
Wisp policy` (HTTP 403). Containers created before the restriction keep running and
restart unchanged. Recreating them, for example with `docker compose up`, is refused
when they need a denied feature. Builders that need privileges, such as a
`docker-container` Buildx builder, cannot be created while `DenyPrivilegedContainers`
is set. The default builder keeps working.

Quit the GUI and daemon and restart after changing policy. Processes read
policy once at startup. Running engines are never stopped by a registry edit.
Run `wisp config policy` to see the restrictions a newly started process reads.
An unreadable, malformed or unsupported value stops initialization.

Open **Settings → General** or **Settings → Docker** to see the managed
switches (telemetry, update checks and the default pipe). A disabled switch
explains which restriction applies. The **Tools** page and the backup dialog
show a notice instead. An administrator can set each value independently. Settings also shows
a notice when a dedicated virtual machine is required. The notice explains
why this release cannot start the engine under that policy.

Restrictions take precedence on load and reload, even if a user edits
`config.toml` directly. Saving a conflicting value through the GUI or CLI
returns an error. When editing raw TOML, explicitly set managed values to
false. Saving effective settings can persist false after a restriction is
removed. Check preferences before re-enabling a feature.

These are application controls for cooperating Wisp processes. The signed-in
account controls its binaries and Docker access. It can also reach the engine
through its WSL distro, which bypasses the `Deny…` checks. Policy cannot constrain
arbitrary software running under that account. The dedicated VM requirement
refuses an unsupported configuration. It does not add VM isolation.
