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

If WSL is missing, Wisp can help after installation. Start the engine from the tray, then open **Dashboard → Install WSL…**. Review the command and choose **Install WSL** to request administrator permission. You can cancel and try again later. Restart Windows yourself when setup finishes.

To install WSL manually, run this once in an administrator terminal, then restart Windows.

```powershell
wsl --install --no-distribution
```

If WSL is older than 2.0.0, update it:

```powershell
wsl --update
```

Installing WSL is the only step that needs administrator rights.

## Install Wisp

> [!WARNING]
> [Wisp v0.3.1](https://github.com/arellak/Wisp/releases/tag/v0.3.1) is still unstable. Use a disposable test environment and back up your data before installing or upgrading. The x64 MSI is unsigned and requires manual updates.

1. Download [Wisp-0.3.1-x64.msi](https://github.com/arellak/Wisp/releases/download/v0.3.1/Wisp-0.3.1-x64.msi) and the matching [SHA-256 file](https://github.com/arellak/Wisp/releases/download/v0.3.1/Wisp-0.3.1-x64.msi.sha256) from GitHub.
2. In the download directory, substitute the actual file name in both commands.

   ```powershell
   Get-FileHash .\Wisp-0.3.1-x64.msi -Algorithm SHA256
   Get-Content .\Wisp-0.3.1-x64.msi.sha256
   ```

   The hash must match the published one exactly. If it does not, delete the file and do not run it.
3. Run the verified MSI. If SmartScreen shows “Windows protected your PC”, choose **More info**, check the file name and choose **Run anyway** only if you trust the release.
4. **Make docker commands use Wisp** selects the `wisp` context by default on a fresh install. Clear it to keep your current context. **Start Wisp when I sign in to Windows** starts the tray at login and is off by default. Choose **Open Wisp** on the last page to launch the app.

The MSI upgrades an existing installation in place. The normal launcher uses standard Wisp. The [optional performance profile](../fast.md#start-the-installed-profile) uses separate storage and starts from PowerShell.

The MSI installs for your account without an administrator prompt. Look for **Wisp** in the Start Menu and in **Settings → Apps → Installed apps**. It adds `%LOCALAPPDATA%\Wisp\bin` to the front of your user `PATH`. The Docker CLI and credential helper live there, with Compose and Buildx under `cli-plugins`. An earlier system `PATH` entry can still select another Docker CLI.

## First run

Open a **new terminal** to pick up the changed `PATH`. Check which programs Windows finds first, then start Wisp.

```powershell
where.exe wisp
where.exe docker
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

Run `wisp context show` to check the choice you made during setup. If you kept another context and want to switch now, run the following command.

```powershell
wisp context use
```

This creates the `wisp` context (`npipe:////./pipe/wisp_engine`) if it is missing and makes docker use it. Verify the destination before trying a container.

```powershell
docker --context wisp run --rm hello-world
```

Useful variants:

- `wisp context show` prints the context docker uses and why.
- `docker --context wisp ps` talks to Wisp once, without switching.
- `wisp context use default` switches docker back to its default context, `npipe:////./pipe/docker_engine`, which Docker Desktop serves when it runs.

`DOCKER_HOST` and `DOCKER_CONTEXT` override the current context. If either is set in your environment, `wisp context show` says so. Unset it, or set `DOCKER_HOST=npipe:////./pipe/wisp_engine`.

## The engine starts and stops by itself

While wispd is running, the first Docker command that needs the engine starts it and waits until it is ready. When nothing has used the engine for 5 minutes, wispd stops it again. See [Memory and idle behaviour](faq.md#memory-and-idle-behaviour) for details about running containers, IDEs, pings and event watchers.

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

While wispd runs, Wisp shows an icon in the notification area. It carries the stroke of the Wisp logo, and its shape and color follow the engine state:

| Icon | Engine |
|---|---|
| Gray ring with a slash | not installed yet |
| Gray ring with the logo stroke | stopped |
| Amber disc with a white stroke | starting |
| Amber ring with the logo stroke | stopping |
| Green disc with a white stroke | running |
| Red disc with an exclamation mark | failed |

The tooltip spells the state out. While the engine runs, it also shows the engine's memory use and limit.

- **Click** the icon to open the Wisp app.
- **Right-click** for the menu: *Open Wisp*, *Start engine*, *Stop engine*, *Restart engine*, *Pause idle shutdown for 1 h* (or *Resume idle shutdown*), *Troubleshoot* and *Quit Wisp*.
- *Quit Wisp* stops the engine and wispd, like `wisp shutdown`, and closes the Wisp window. It asks first while the engine runs.
- While the engine runs, *Containers* lists the running containers, each with *Open logs*, *Restart* and *Stop*. The list follows the engine's container events.

The tray shows **Starting Wisp engine…** if a Docker request triggers a start that takes more than one second. A start lasting at least 20 seconds also gets a completion notice, and so does a start, stop or restart chosen in the tray menu. Wisp also reports engine failures, containers running out of memory and Docker Desktop's backend running. Turn notifications off with `wisp config set general.notifications false`.

## The Wisp app

Open the app from the tray icon. It has these pages:

- **Dashboard:** engine state, memory and CPU, disk use, container counts and the running containers. *Reclaim disk space* gives free disk space back to Windows.
- **Containers**, **Compose**, **Images**, **Volumes**, **Networks:** list, inspect and manage Docker objects. Compose projects can be brought up, down, restarted, stopped and pulled. *Logs* on the Containers and Compose toolbars, the log button on each row, and the row's right-click menu open the logs directly.

*Pull image* in the top bar, or Ctrl+P on any page, pulls an image. It accepts a name such as `nginx:1.27`, a `docker pull` or `docker run` command, or a Docker Hub link, and shows the full reference before it pulls. Ctrl+V on the Images page opens it with the image on the clipboard. When the engine is stopped, pulling starts it.
- **Settings:** shows the current configuration and the About details. Change settings with `wisp config` (below).
- **Troubleshoot:** the `wisp doctor` checks, the daemon and engine log, a diagnostics bundle, and repair actions: restart the engine or wispd, reset settings, factory reset or purge the engine.

Closing the window ends the app. wispd and the engine keep running.

### Paste a Compose configuration

1. Select **Compose → New project**. Give the project a unique name such as `my-app`. This overrides any top-level `name` in the YAML.
2. Choose a folder by entering its full path or leave the suggested folder under `Downloads\Wisp projects`. Relative paths, including build contexts and environment files, use that folder.
3. Paste your YAML. Review images, commands, environment variables and mounts before running it. Only use configurations you trust. Wisp saves the original text, including any secrets you paste.
   If the YAML uses variables such as `${UPLOAD_LOCATION}` (Immich, for example, ships an `example.env`), paste that file's contents into **.env**. Wisp saves them as `.env` next to `compose.yaml`, where Compose reads them. Wisp never replaces an existing `.env`. Leave the field empty to use a `.env` that is already in the folder. If a variable is missing, the error lists it.
4. If prompted, select **Start engine**, then **Save and start**. Wisp checks the configuration with `docker compose config --quiet`, saves `compose.yaml` without replacing an existing file and runs `up --detach`. A validation error keeps the editor open for corrections.

The output dialog shows the command and its progress. If startup fails after validation, the saved file stays in the project folder. Use the Compose page to manage the containers after startup.

### Publish an image

1. In **Images → Registries**, log in to the target registry. Wisp saves this login in Windows Credential Manager. Push uses the bundled Docker CLI and your Docker config.
2. Select the local tag. To publish under a different name, use **Tag** first, for example `registry.example.com/team/app:v2`.
3. Open **Details**. **Analysis** shows the largest layer and total size reported by Docker history. Shared layers can reduce the actual upload size.
4. Choose **Push…** and check the full destination and image ID. **Push tag** publishes only that tag and can replace the remote version. Anyone with read access to the repository may be able to download it.

**Cancel push** stops the local upload. Check the registry before retrying because some layers or the tag may already have arrived.

Use **Registries → Browse** to list up to 100 repositories or tags on HTTPS registries that support the Distribution API and Basic authentication with a saved Wisp login. If the registry restricts its catalog, enter a known repository name such as `team/app` to look up tags directly. For Docker Hub or registries with other sign-in methods, browse on the registry website.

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
