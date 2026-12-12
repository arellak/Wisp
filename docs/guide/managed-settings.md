# Manage Wisp settings on Windows

Administrators can set these DWORD values under
`HKEY_LOCAL_MACHINE\SOFTWARE\Policies\Wisp`. Use 1 to enforce a restriction.
Use 0 or remove the value to release it. Leave write access with administrators.

| Value | Effect when enabled |
|---|---|
| `DisableTelemetry` | Forces performance reporting off, including on first run. |
| `DisableDefaultPipe` | Prevents Wisp from serving the default Docker pipe. The private Wisp pipe remains available. |
| `RequireDedicatedVM` | Prevents daemon startup. Wisp currently supports shared WSL only. |

Quit the GUI and daemon and restart after changing policy. Processes read
policy once at startup. Running engines are never stopped by a registry edit.
Run `wisp config policy` to see the restrictions a newly started process reads.
An unreadable, malformed or unsupported value stops initialization.

Open **Settings → General → Privacy** or **Settings → Docker** to see
the managed switches. A disabled switch explains which restriction applies.
An administrator can disable either one independently. Settings also shows
a notice when a dedicated virtual machine is required. The notice explains
why this release cannot start the engine under that policy.

Restrictions take precedence on load and reload, even if a user edits
`config.toml` directly. Saving a conflicting value through the GUI or CLI
returns an error. When editing raw TOML, explicitly set managed values to
false. Saving effective settings can persist false after a restriction is
removed. Check preferences before re-enabling a feature.

These are application controls for cooperating Wisp processes. The signed-in
account controls its binaries and Docker access. Policy cannot constrain
arbitrary software running under that account. The dedicated VM requirement
refuses an unsupported configuration. It does not add VM isolation.
