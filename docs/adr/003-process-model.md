# ADR-003: Process model: per-user wispd daemon with tray, on-demand GUI, wisp CLI

- Status: Accepted (2026-12-11)
- Issue: [#4](https://github.com/arellak/Wisp/issues/4)

## Context
Docker Desktop keeps a GUI process (Electron), a backend and several helpers running all the time. Wisp should only keep resident what is needed to serve the Docker API and show a tray icon.

## Decision
- **`wispd`** is a **per-user background process**, not a Windows service. WSL distros are registered per user, and `wsl.exe` must run in the user's session. It is started at login (#59) and owns:
  - the engine supervisor (distro start and stop through `wisp-platform`)
  - the Docker API endpoint `\\.\pipe\wisp_engine` (#26) and the control endpoint `\\.\pipe\wisp` (#25)
  - the tray icon (#44)
  - idle and activity tracking (#37) and resource metrics (#41)
- **`wisp-gui`** is a separate Slint process (#5). The tray or the CLI starts it on demand, and it **exits completely when its window closes**, so the GUI costs 0 MB while it is closed. It talks to `wispd` over IPC, and to the engine through the relay pipe using `bollard`.
- **`wisp`** (CLI) is a short-lived process that talks to `wispd` over IPC. If `wispd` is not running, `wisp start` launches it.
- **`wisp-agent`** runs inside the distro as root and supervises `containerd` and `dockerd` (#23).
- Only one `wispd` runs per user session. The control pipe doubles as the single-instance lock (#25).
- No elevation (admin rights) is needed at runtime. Only installing WSL itself may need it (#58).

## Alternatives considered
- A Windows service running as SYSTEM: WSL distros are per user, so this needs impersonation hacks, and it is a bigger security surface.
- A combined daemon and GUI process: the GUI's memory would stay resident.
- A separate tray process: an extra process for no benefit, since the tray fits into wispd's event loop.

## Consequences
- wispd needs a Win32 message loop thread for the tray next to its tokio runtime.
- When the user logs off, wispd and the distro stop. That is the expected behavior for a developer tool.

## Related
- Related: [#5](https://github.com/arellak/Wisp/issues/5), [#6](https://github.com/arellak/Wisp/issues/6), [#7](https://github.com/arellak/Wisp/issues/7), [#25](https://github.com/arellak/Wisp/issues/25), [#44](https://github.com/arellak/Wisp/issues/44), [#59](https://github.com/arellak/Wisp/issues/59).
