# Getting started

Wisp runs the Docker engine in its own WSL 2 distro, `wisp`, and serves the Docker API on the named pipe `\\.\pipe\wisp_engine`. `docker`, `docker compose` and other Docker API clients talk to it through the `wisp` docker context.

Wisp has three programs:

| Program | What it does |
|---|---|
| `wispd.exe` | The per-user daemon. It shows the tray icon, starts and stops the engine and relays the Docker API. |
| `wisp.exe` | The command line. It starts wispd when needed. |
| `wisp-gui.exe` | The app window. wispd starts it on demand. It uses no memory while closed. |

## Requirements

- Windows 10 22H2 or newer, or Windows 11, on x64.
- WSL 2.0.0 or newer. Check it with `wsl --version`.
- Hardware virtualization (Intel VT-x or AMD-V/SVM) enabled in the BIOS/UEFI.

You do not need a Linux distro of your own. Wisp brings the `wisp` distro.

### Install or update WSL

If `wsl --version` fails, install WSL. Run this once in an administrator terminal, then restart Windows:

```powershell
wsl --install --no-distribution
```

If WSL is older than 2.0.0, update it:

```powershell
wsl --update
```

Installing WSL is the only step that needs administrator rights.

## Install Wisp

> **Status:** there is no release yet. The installer is tracked in [#58](https://github.com/arellak/Wisp/issues/58), and code signing in [#56](https://github.com/arellak/Wisp/issues/56). This section describes the installer as specified there.

1. Download `Wisp-<version>-x64.msi` from the [releases page](https://github.com/arellak/Wisp/releases).
2. Check the download against the SHA256 checksum published with the release:

   ```powershell
   Get-FileHash .\Wisp-<version>-x64.msi -Algorithm SHA256
   ```

   The hash must match the published one exactly. If it does not, delete the file and do not run it.
3. Run the MSI. Releases are not code-signed yet, so Windows SmartScreen shows "Windows protected your PC". Click **More info**, check that the file name is the one you downloaded, then click **Run anyway**.

The MSI installs for your user only, into `%LOCALAPPDATA%\Programs\Wisp`, without an administrator prompt. It adds Start Menu shortcuts and an entry in *Settings > Apps > Installed apps*. It also puts Wisp's docker CLI bundle on your user `PATH`: `docker.exe`, `docker-credential-wincred.exe` and the `compose` and `buildx` plugins.

## First run

Start Wisp:

```powershell
wisp start
```

This starts wispd if it is not running, then the engine. On the very first start, wispd imports the `wisp` WSL distro from the bundled `wisp-distro.tar.gz`. That takes longer than later starts. Later starts reuse the installed distro.

Check the state:

```powershell
wisp status
wisp doctor
```

`wisp doctor` checks WSL, wispd, the engine and your docker setup. Each problem comes with a hint. See [Troubleshooting](troubleshooting.md).

## Point docker at Wisp

Make the `wisp` docker context the current one:

```powershell
wisp context use
```

This creates the `wisp` context (`npipe:////./pipe/wisp_engine`) if it is missing and makes docker use it. Then try it:

```powershell
docker run --rm hello-world
```

Useful variants:

- `wisp context show` prints the context docker uses and why.
- `docker --context wisp ps` talks to Wisp once, without switching.
- `wisp context use default` switches docker back to its default context, `npipe:////./pipe/docker_engine`, which Docker Desktop serves when it runs.

`DOCKER_HOST` and `DOCKER_CONTEXT` override the current context. If either is set in your environment, `wisp context show` says so. Unset it, or set `DOCKER_HOST=npipe:////./pipe/wisp_engine`.

## The engine starts and stops by itself

You do not need to start the engine before using docker. The first Docker API request starts a stopped engine and waits until it is ready. When nothing has used the engine for 5 minutes (no running containers, no requests in flight), wispd stops it again. See [Memory and idle behaviour](faq.md#memory-and-idle-behaviour) for the details and settings.

Manual control:

| Command | Effect |
|---|---|
| `wisp start` | Start the engine, and wispd first if needed |
| `wisp stop` | Stop the engine; wispd keeps running |
| `wisp restart` | Stop and start the engine |
| `wisp shutdown` | Stop the engine and wispd |
| `wisp status` | Show wispd and the engine; `-w` keeps it on screen |
| `wisp stats` | Live CPU, memory, network and disk use of the engine and its containers |
| `wisp logs` | wispd and engine logs; `--engine`, `--daemon`, `-f`, `--since 10m` |
| `wisp version` | Versions of wisp and wispd |
| `wisp uninstall` | Remove Wisp's distro, data, docker context, `PATH` entry and login entry; asks first, `--keep-data` keeps the engine data ([Uninstall](../install.md#uninstall)) |

## The tray icon

While wispd runs, Wisp shows an icon in the notification area. Its shape and color follow the engine state:

| Icon | Engine |
|---|---|
| Gray ring with a slash | not installed yet |
| Gray ring | stopped |
| Amber ring with a dot | starting |
| Amber ring | stopping |
| Green disc | running |
| Red disc with an exclamation mark | failed |

The tooltip spells the state out. While the engine runs, it also shows the engine's memory use and limit.

- **Click** the icon to open the Wisp app.
- **Right-click** for the menu: *Open Wisp*, *Start engine*, *Stop engine*, *Restart engine*, *Pause idle shutdown for 1 h* (or *Resume idle shutdown*), *Troubleshoot* and *Quit Wisp*.
- *Quit Wisp* stops the engine and wispd, like `wisp shutdown`. It asks first while the engine runs.

Wisp notifies you when the engine fails, when a start took 20 s or longer, when a container runs out of memory, and when it sees Docker Desktop's backend running. Turn notifications off with `wisp config set general.notifications false`.

## The Wisp app

Open the app from the tray icon. It has these pages:

- **Dashboard:** engine state, memory and CPU, disk use, container counts and the running containers. *Reclaim disk space* gives free disk space back to Windows.
- **Containers**, **Compose**, **Images**, **Volumes**, **Networks:** list, inspect and manage Docker objects. Compose projects can be brought up, down, restarted, stopped and pulled. *Logs* on the Containers and Compose toolbars, the log button on each row, and the row's right-click menu open the logs directly.

*Pull image* in the top bar, or Ctrl+P on any page, pulls an image. It accepts a name such as `nginx:1.27`, a `docker pull` or `docker run` command, or a Docker Hub link, and shows the full reference before it pulls. Ctrl+V on the Images page opens it with the image on the clipboard. When the engine is stopped, pulling starts it.
- **Settings:** shows the current configuration and the About details. Change settings with `wisp config` (below).
- **Troubleshoot:** the `wisp doctor` checks, the daemon and engine log, a diagnostics bundle, and repair actions: restart the engine or wispd, reset settings, factory reset or purge the engine.

Closing the window ends the app. wispd and the engine keep running.

## Start at login

Wisp does not start at login by default. Turn it on:

```powershell
wisp autostart on
```

At login, wispd starts in the tray only. The engine still starts on the first docker command. `wisp autostart status` shows whether Windows lets the entry run; Windows' *Startup apps* switch wins. See [Autostart](faq.md#autostart).

## Settings

Settings live in `%APPDATA%\Wisp\config.toml`. A missing file means all defaults.

```powershell
wisp config get                              # all settings
wisp config get engine.idle_timeout          # one setting
wisp config set resources.memory_max 4GiB    # change one
wisp config edit                             # edit a copy in EDITOR or Notepad, checked before saving
wisp config path                             # where the file is
```

Changes made through `wisp config` apply at once where possible, and otherwise at the next engine start. Every setting is described in [config.md](../config.md).

## Where Wisp keeps its files

| Path | Contents |
|---|---|
| `%APPDATA%\Wisp\config.toml` | Settings |
| `%LOCALAPPDATA%\Wisp\distro\` | `ext4.vhdx`, the engine disk with all images, containers and volumes |
| `%LOCALAPPDATA%\Wisp\logs\` | Logs of wispd, the CLI and the app |
| `%LOCALAPPDATA%\Wisp\diag\` | Diagnostics bundles from `wisp diag` |
| `%LOCALAPPDATA%\Wisp\migration\` | Progress of `wisp migrate` |

## Next steps

- Coming from Docker Desktop: [Switching from Docker Desktop](switching-from-docker-desktop.md).
- Questions about memory, disk, ports and file sharing: [FAQ](faq.md).
- Something does not work: [Troubleshooting](troubleshooting.md).
