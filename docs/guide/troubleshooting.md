# Troubleshooting

Start with:

```powershell
wisp doctor
```

It checks WSL, wispd, the engine and your docker setup, and prints one line per check with a hint for each problem. It does not start wispd or the engine. The exit code is 0 when everything is fine, 1 with errors and 2 with warnings only. `--json` prints the report as JSON.

The app's **Troubleshoot** page runs the same checks, shows the logs and offers repairs. Open it from the tray menu: *Troubleshoot*.

Each section below covers one check, in the order `wisp doctor` prints them.

- [WSL](#wsl) · [WSL default version](#wsl-default-version) · [Virtualization](#virtualization) · [WSL default distro](#wsl-default-distro)
- [Wisp distro](#wisp-distro) · [Wisp config](#wisp-config) · [wispd](#wispd) · [Engine](#engine)
- [Docker API pipe](#docker-api-pipe) · [Docker API ping](#docker-api-ping) · [docker context](#docker-context) · [docker_engine pipe](#docker_engine-pipe)
- [docker CLI](#docker-cli) · [Credential store](#credential-store) · [Docker Desktop](#docker-desktop)
- [Windows bind mounts](#windows-bind-mounts) · [Published ports](#published-ports) · [Engine disk](#engine-disk) · [Shared WSL settings](#shared-wsl-settings)
- [Other problems](#other-problems) · [Diagnostics bundle](#diagnostics-bundle)

## WSL

**Symptom:** `wisp start` fails with "WSL is not installed" or "is too old".

**Check:** `wsl --version` works and reports WSL 2.0.0 or newer.

**Fix:**

- Not installed: run `wsl --install --no-distribution` in an administrator terminal, then restart Windows.
- Too old, or only the WSL built into Windows: run `wsl --update`.

When WSL is not usable, the next two checks are skipped.

## WSL default version

**Symptom:** a warning that new WSL distros default to WSL 1.

**Check:** the default version for new distros is 2.

**Fix:** `wsl --set-default-version 2`. Wisp itself always uses WSL 2; the warning is for other tools.

## Virtualization

**Symptom:** "hardware virtualization is not available, so WSL 2 cannot start".

**Check:** the CPU's virtualization extensions and the Windows feature *Virtual Machine Platform* are on.

**Fix:** enable Intel VT-x or AMD-V/SVM in the BIOS/UEFI settings. Run `wsl --install --no-distribution` to turn on *Virtual Machine Platform*. Restart Windows.

## WSL default distro

**Symptom:** `wsl` without `-d` opens Docker Desktop's `docker-desktop` distro.

**Check:** the default WSL distro is not one of Docker Desktop's.

**Fix:** pick your own distro with `wsl --set-default <distro>`. `wsl --list` shows the names.

## Wisp distro

**Symptom:** the engine does not start, and the error says the `wisp` distro "is not managed by Wisp".

**Check:** the `wisp` WSL distro is either not installed yet (fine: `wisp start` installs it) or registered from `%LOCALAPPDATA%\Wisp\distro`.

**Fix:** another distro already uses the name `wisp`. Wisp does not touch it. Rename or unregister that distro yourself, after backing up its data, then run `wisp start`.

A warning that the registration cannot be read usually means WSL itself has a problem; run `wsl --list --verbose`.

## Wisp config

**Symptom:** a setting has no effect, or wispd rejects a change.

**Check:** `%APPDATA%\Wisp\config.toml` parses, its values are valid, and it has no unknown keys.

**Fix:**

- Unknown settings (warning): Wisp ignores them. Fix typos or remove them. `wisp config get` lists the valid ones.
- Invalid file (error): fix the file. Until then, a running wispd keeps its last valid settings. `wisp config edit` checks your changes before saving.

## wispd

**Symptom:** `wisp` commands say wispd is not running or cannot be reached.

**Check:** wispd runs and answers on its control pipe.

**Fix:**

- Not running (warning): `wisp start`. To start it at login, `wisp autostart on`.
- "wisp and wispd come from different Wisp versions": reinstall Wisp.
- Timeout: wispd is busy or hangs. See `wisp logs --daemon`.
- "The control pipe belongs to another account": another Windows session runs Wisp. Sign it out.

When wispd is not running, the *Engine* check is skipped.

## Engine

**Symptom:** docker commands fail, or the tray icon is red.

**Check:** the engine's state. *Stopped* and *not installed* are fine: the engine starts on the first docker command (or on `wisp start` when `engine.lazy_start` is off).

**Fix:** for *failed*, read the reason in the check, then:

```powershell
wisp logs --engine
wisp restart
```

## Docker API pipe

**Symptom:** docker reports that it cannot connect to `npipe:////./pipe/wisp_engine`.

**Check:** `\\.\pipe\wisp_engine` exists and wispd serves it.

**Fix:**

- "served by \<program\>, not by wispd": quit that program. Docker clients using the `wisp` context would talk to it.
- "wispd runs but does not serve it": see `wisp logs --daemon` for the reason.
- "belongs to another account": another user's Wisp, or another program, holds the pipe name.
- "all its instances are busy": usually temporary. Run `wisp doctor` again.

## Docker API ping

**Symptom:** the pipe exists, but docker commands hang or fail.

**Check:** `GET /_ping` through the pipe gets an answer with the API version and the OS type. Skipped when the engine is not running.

**Fix:**

```powershell
wisp logs --engine
wisp restart
```

## docker context

**Symptom:** docker commands work but show Docker Desktop's containers and images, or a different engine.

**Check:** docker uses the `wisp` context, and that context points at `npipe:////./pipe/wisp_engine`. It also reports *why* docker uses its context: `DOCKER_HOST`, `DOCKER_CONTEXT`, `config.json` or the default.

**Fix:**

- `wisp context use` switches docker to Wisp, and creates or repairs the `wisp` context.
- `DOCKER_HOST` is set: unset it, or set it to `npipe:////./pipe/wisp_engine`.
- `DOCKER_CONTEXT` is set: unset it, or set it to `wisp`.

Starting Docker Desktop resets the current context in `config.json`. Run `wisp context use` again afterwards.

## docker_engine pipe

**Symptom:** an IDE plugin or Testcontainers talks to Docker Desktop, or finds no Docker at all, while `docker` works with Wisp.

**Check:** who serves `\\.\pipe\docker_engine`, the default pipe for tools that ignore docker contexts. Nobody, Wisp, Docker Desktop or another program.

**Fix:** see [Tools that ignore docker contexts](faq.md#tools-that-ignore-docker-contexts): set `DOCKER_HOST=npipe:////./pipe/wisp_engine` for the tool, or quit Docker Desktop and turn on `docker.serve_default_pipe`.

## docker CLI

**Symptom:** `docker` is not found, or `docker compose` behaves differently than expected.

**Check:** the first `docker.exe` on `PATH`, and whether it is Wisp's.

**Fix:**

- No docker CLI on `PATH`: install Wisp with its CLI bundle, or put a docker CLI on `PATH`.
- Docker Desktop's CLI comes first: it works with the `wisp` context, but its version and plugins can differ from Wisp's. Docker Desktop's folder is in the system `PATH`, which Windows searches before your user `PATH`, so this only changes when you uninstall Docker Desktop or remove its folder from the system `PATH` as an administrator.

## Credential store

**Symptom:** `docker login` or pulls from a private registry fail, or will fail once Docker Desktop is gone.

**Check:** `credsStore` in `%USERPROFILE%\.docker\config.json` (or under `DOCKER_CONFIG`).

**Fix:** if it is `desktop`, set it to `wincred`:

```json
{
  "credsStore": "wincred"
}
```

Then run `docker login` for each registry that asks again. With `desktop` and Docker Desktop still installed, this is a warning; once `docker-credential-desktop.exe` is gone, it is an error. See [Credentials](switching-from-docker-desktop.md#credentials).

## Docker Desktop

**Symptom:** high memory use, port conflicts, or docker talking to the wrong engine.

**Check:** whether Docker Desktop is installed and running.

**Fix:** both engines use memory in the same WSL VM. Quit Docker Desktop while you use Wisp, and turn off its *Start Docker Desktop when you sign in*. See [Running both side by side](switching-from-docker-desktop.md#running-both-side-by-side).

## Windows bind mounts

**Symptom:** a container is slow, or hot reload misses changes, in a project on `C:\`.

**Check:** running containers' bind mounts from Windows drives (`/mnt/<drive>/...`) and whether any reaches `docker.bind_mount_warn_mib` (default 512 MiB). Skipped when the engine is not running, when the scan did not finish in time, or when the threshold is `0`.

**Fix:** find the sources with

```powershell
docker --context wisp inspect <container> --format '{{json .Mounts}}'
```

Move dependency folders into named volumes and turn on polling for file watchers. See [Bind mounts](faq.md#bind-mounts-performance-and-file-watching).

## Published ports

**Symptom:** a container runs, but `http://localhost:<port>` does not answer.

**Check:** for each running container, each published TCP port on `0.0.0.0`, `::` or a loopback address is connected to from Windows over loopback. Ports on other addresses and UDP ports are counted as untested. Skipped when the engine is not running.

**Fix:** for each failed address:

1. `docker --context wisp port <container>` shows the mapping.
2. Check that the application inside the container listens on `0.0.0.0`, not only on `127.0.0.1` of the container, and has finished starting (`docker logs <container>`).
3. Check that no Windows program or other engine already uses the port.
4. Check firewall and VPN software that filters WSL traffic.

A successful check only proves that something accepted the connection. Test the application itself with its own client. More: [ports.md](../research/ports.md).

## Engine disk

**Symptom:** pulls or builds fail with "no space left on device", or Windows runs low on space.

**Check:** the engine disk's size on the host and the free space of its drive. It warns below 10 GiB free, or below a tenth of a smaller drive.

**Fix:**

```powershell
wisp disk usage
docker system df
docker image prune
docker builder prune
wisp disk compact
```

To put the disk on another drive, see [How do I move the disk](faq.md#how-do-i-move-the-disk-to-another-drive).

## Shared WSL settings

**Symptom:** the engine gets less memory or fewer CPUs than expected, or networking behaves differently from other machines.

**Check:** reports the WSL VM settings in `%USERPROFILE%\.wslconfig` that affect Wisp: `memory`, `processors`, `swap`, `networkingMode`, `vmIdleTimeout`, `autoMemoryReclaim` and `hostAddressLoopback`. These are the configured values; a running VM may still use older ones. This check never fails.

**Fix:** use `[resources]` in Wisp's config for Wisp-only limits. To change the shared file, see [.wslconfig](faq.md#wslconfig).

## Other problems

### docker commands fail with "Wisp engine did not start within 60s"

The engine did not become ready within `engine.start_timeout` (default `1m`; the first start, which installs the engine, gets two more minutes). Run `wisp logs --engine` and `wisp doctor`. On slow machines, raise the timeout:

```powershell
wisp config set engine.start_timeout 2m
```

### "Wisp engine is stopped. Run `wisp start`."

`engine.lazy_start` is `false`. Run `wisp start`, or set it back to `true`.

### A bind mount is rejected

Wisp explains why in the error, for example for relative paths, Git Bash path conversion, network shares or paths in other WSL distros. See [Which host paths can I mount?](faq.md#which-host-paths-can-i-mount).

### A container cannot reach a service on Windows

See [host.docker.internal](faq.md#hostdockerinternal). In WSL's default NAT mode, the Windows firewall needs an allow rule for the port.

### Logs

```powershell
wisp logs                    # wispd and engine, last 200 lines
wisp logs --engine -f        # engine only, keep following
wisp logs --daemon --since 30m
```

The log files are in `%LOCALAPPDATA%\Wisp\logs`. Set `WISP_LOG=debug` before starting wispd for more detail.

### Repairs in the app

The Troubleshoot page has, from mild to drastic:

| Action | Effect |
|---|---|
| Restart the engine | Stops and starts the engine |
| Restart wispd | Stops the engine and wispd, then starts wispd again |
| Reset settings | Writes the default `config.toml`. Images, containers and volumes stay. |
| Factory reset engine | Deletes all engine data and starts a fresh engine. Wisp's settings stay. |
| Purge engine data | Removes the engine disk. The next start installs a fresh engine. |

The last two delete every image, container and volume in Wisp. They ask you to type a confirmation phrase.

## Diagnostics bundle

When you report a problem, attach a diagnostics bundle:

```powershell
wisp diag
```

(`wisp diagnose` is the same.) It writes `%LOCALAPPDATA%\Wisp\diag\wisp-diag-<date>-<time>.zip` (UTC) and lists its files. It works without wispd. The app's Troubleshoot page has the same action: *Create bundle*.

The zip contains:

| File | Contents |
|---|---|
| `README.txt` | What the files are and what was redacted |
| `versions.json` | Versions of Wisp, wispd, the engine, WSL and Windows |
| `doctor.json` | The `wisp doctor` results |
| `config.toml` | Wisp's settings |
| `docker/` | The docker CLI's `config.json`, and `docker info` while the engine runs |
| `wslconfig.txt` | `%USERPROFILE%\.wslconfig` |
| `metrics.json`, `disk.json` | The last five minutes of resource samples, and the disk usage |
| `logs/` | The end (up to 2 MiB each) of the six newest wispd, engine and app log files |
| `problems.txt` | What could not be collected |

Before anything is written, Wisp redacts:

- registry logins, tokens, passwords, `Authorization` headers and credentials in URLs, replaced with `<redacted>`;
- environment variable values (the names stay);
- your home directory, replaced with `%USERPROFILE%`, and your user name with `<user>`;
- the computer's name, replaced with `<hostname>`;
- registry host names of credential helpers, replaced with `<registry-N>`.

Redaction is pattern-based. Read the files before you share the zip, and remove anything you do not want to share, such as project paths or image names.
