# Installing Wisp

Wisp ships as a per-user MSI, `Wisp-<version>-x64.msi` ([#58](https://github.com/arellak/Wisp/issues/58)). It installs for your Windows account only and never asks for administrator rights.

> [!WARNING]
> [Wisp v0.3.1](https://github.com/arellak/Wisp/releases/tag/v0.3.1) is **still unstable**. The Windows x64 MSI is unsigned and automatic updates are disabled. Use a disposable test environment. Back up your data and keep production workloads elsewhere. Installing the MSI upgrades an existing copy in place.

## Requirements

**Performance reports are enabled by default.** To opt out before launch, check **Turn off sharing Wisp performance and PC specs** in setup or pass `WISP_NO_TELEMETRY=1` to a silent install. Upgrades keep a saved opt-out. See [the report contents and privacy controls](telemetry.md). Local builds without a configured receiver send nothing.

- Windows 10 22H2 or Windows 11 on x64.
- WSL 2.0.0 or later, with the Virtual Machine Platform feature, and hardware virtualization enabled in the firmware.

Setup checks for WSL and Virtual Machine Platform and shows a notice when one is missing. It leaves Windows features unchanged. If starting the engine reports that WSL is missing, open **Dashboard → Install WSL…**. Review the command, confirm **Install WSL** and approve the Windows prompt. Only this separate step requests elevation. You can cancel it. Restart Windows yourself after a successful install.

Alternatively, open a terminal **as administrator**, run the command below and restart Windows.

```powershell
wsl --install --no-distribution
```

Then run `wisp doctor` in a new terminal. It also checks hardware virtualization, which setup cannot see.

## Download and verify

[Wisp-0.3.1-x64.msi](https://github.com/arellak/Wisp/releases/download/v0.3.1/Wisp-0.3.1-x64.msi) · [SHA-256](https://github.com/arellak/Wisp/releases/download/v0.3.1/Wisp-0.3.1-x64.msi.sha256) · [Software inventory](https://github.com/arellak/Wisp/releases/download/v0.3.1/Wisp-0.3.1-x64.cdx.json)

Open **Wisp** from the Start menu for the standard engine. The [optional performance profile](fast.md#start-the-installed-profile) starts separately from PowerShell and has its own persistent disk. Close any active profile before upgrading.

Wisp is **not code-signed yet** ([#56](https://github.com/arellak/Wisp/issues/56)), so Microsoft Defender SmartScreen warns when you open the MSI ("Windows protected your PC"). Check the download before you run it:

```powershell
Get-FileHash .\Wisp-0.3.1-x64.msi -Algorithm SHA256
Get-Content .\Wisp-0.3.1-x64.msi.sha256
```

Use the actual version and architecture in the file name. Compare the hash with the matching `.msi.sha256` on the release page. Stop if it differs. If the hash matches and you trust the release, choose **More info → Run anyway** when SmartScreen warns. The signature on an automatic update manifest is independent of Windows code signing.

## What setup does

| Change | Where |
|---|---|
| Programs and the engine image | `%LOCALAPPDATA%\Wisp\bin` contains `wispd.exe`, `wisp.exe`, `wisp-gui.exe`, `docker.exe`, `docker-credential-wincred.exe`, `wisp-distro.tar.gz` and the optional [`wisp-wsl.sh` launcher](guide/faq.md#can-i-use-a-linux-docker-cli-in-another-wsl-distribution) |
| Docker CLI plugins | `%LOCALAPPDATA%\Wisp\bin\cli-plugins`: `docker-compose.exe`, `docker-buildx.exe` |
| License texts | `%LOCALAPPDATA%\Wisp`: `LICENSE.txt`, `NOTICE.txt`, `THIRD_PARTY_NOTICES.md` |
| `PATH` | `%LOCALAPPDATA%\Wisp\bin` goes first in your **user** `PATH`. Windows puts the system `PATH` before the user `PATH`, so a Docker Desktop install in the system `PATH` still wins; `wisp doctor` tells you which `docker.exe` runs. |
| Start Menu | A **Wisp** shortcut that opens the app (`wispd.exe --show`). |
| Docker CLI plugins | `wisp context plugins` adds `%LOCALAPPDATA%\Wisp\bin\cli-plugins` to `cliPluginsExtraDirs` in `%USERPROFILE%\.docker\config.json`, after keeping a backup. It never overwrites a plugin in `%USERPROFILE%\.docker\cli-plugins`, and it does not put Wisp's folder ahead of a newer compose or buildx. When Wisp's folder cannot go into `cliPluginsExtraDirs`, it copies a plugin that is missing there and notes the copy in `%LOCALAPPDATA%\Wisp\state\cli-plugins.json`. |
| Add/Remove Programs | An entry for your account. |

The options page offers two choices:

- **Make docker commands use Wisp** (on by default for a new install, off for an upgrade): runs `wisp context use wisp`. Other contexts, such as Docker Desktop's `desktop-linux`, stay. Switch back with `docker context use <name>`.
- **Start Wisp when I sign in to Windows** (off by default): runs `wisp autostart on`, which writes the `Wisp` value in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` and sets `general.start_at_login` ([#59](https://github.com/arellak/Wisp/issues/59)). Change it later with `wisp autostart on|off`.

The final page can open Wisp. The first engine start imports the bundled distro. If Wisp detects Docker Desktop and you have not copied anything yet, the Dashboard offers [Migrate from Docker Desktop](guide/switching-from-docker-desktop.md). Setup never starts a migration.

Silent install, with the same choices as properties:

```powershell
msiexec /i Wisp-0.3.1-x64.msi /qn WISP_AUTOSTART=1 WISP_USE_CONTEXT=""
```

Steps that run `wisp.exe` never fail the install. If one fails, it is in the MSI log (`msiexec /i ... /l*v setup.log`), and `wisp doctor` shows what is missing.

## Automatic updates

**Version 0.3.1 requires manual updates.** Download and verify each new installer from [GitHub Releases](https://github.com/arellak/Wisp/releases). The process below applies to builds with a configured update key and signed release manifests.

wispd looks for a new release once a day ([config.md](config.md#updates) has the settings). It downloads `latest.json` and `latest.json.sig` from the latest GitHub release of `arellak/Wisp` over HTTPS, checks the manifest's ed25519 signature against the key built into Wisp, then downloads the MSI it names and checks its SHA256 and size. Only then do the tray and the app show **Update available**. A manifest or MSI that fails a check is never offered; Settings → About shows why.

**Install** in the app asks first and says how many containers run. After you confirm, wispd stops the engine gracefully, which stops the containers, and exits. A copy of wispd (`%LOCALAPPDATA%\Wisp\updates\wisp-updater.exe`) waits for it, checks the MSI's SHA256 once more and runs `msiexec /i <msi> /passive /norestart`, per user and without a UAC prompt, then starts the new wispd, which starts the engine again if it ran before. The new engine image is imported in place on that start ([#24](https://github.com/arellak/Wisp/issues/24)). Images, containers and volumes stay. The msiexec log is in `%LOCALAPPDATA%\Wisp\updates\logs`. When msiexec fails, the old version keeps running and the app shows the error.

If Windows needs a restart to replace files in use (installer exit code 3010 or 1641), the tray and the app show **Restart Windows to finish the update**. The app also shows the warning in **Settings → About**. The old version can still be running. The warning clears when wispd confirms the installed version is running.

**Rollback.** wispd keeps the MSI of the new version until the engine's first start succeeds. If that start fails, the app and the tray offer to go back. **Go back** downloads and verifies the earlier release's signed manifest and MSI (`v<version>/latest.json`), removes the new version and installs the earlier one with your options. The earlier engine image goes back in place on the next start; the data stays. If the earlier version does not install, the new one is installed again.

The repository must be public, or the release assets reachable without a token, for the download to work.

## Release signing key

Update manifests are signed with an ed25519 key. The public half is committed as [release/update-key.pub](../release/update-key.pub) and compiled into every build. The repository starts with a placeholder there, and `cargo xtask package` refuses to build an MSI with it (`--allow-placeholder-key` builds one that never updates itself, for development).

Create the key once, on a trusted machine, into a folder outside the repository:

```powershell
cargo xtask release-keygen --out E:\wisp-release-key --install
git add release/update-key.pub; git commit -m "chore(release): the update signing key"
```

`--install` writes the public key to `release/update-key.pub` while it is still the placeholder; without it, copy `wisp-update.pub` there yourself. The command refuses a folder inside the repository and never overwrites a key.

Keep `wisp-update.key` offline, for example on an encrypted USB stick or in a password manager, with a backup in a second place. Never commit it, put it in CI or send it anywhere. Anyone who has it can push an update to every Wisp install. If you lose it, installed versions can no longer be updated automatically: commit a new public key and ask users to install the next MSI by hand. If it leaks, do the same at once.

For each release:

```powershell
cargo xtask package -j 4
cargo xtask release-manifest --key E:\wisp-release-key\wisp-update.key --notes notes.md
```

`release-manifest` writes `latest.json` and `latest.json.sig` next to `dist\Wisp-<version>-x64.msi`; it checks that the key matches the committed one and verifies its own signature. Upload the MSI, its `.sha256`, `latest.json` and `latest.json.sig` to the release tagged `v<version>`. `--min-distro-version` sets the oldest engine image the release upgrades in place (default: the release version).

### Publishing x64 and ARM64 together

Build each package on its [native host](arm64.md) from the same commit with the same public key. Verify each package against the checksum and inventory from its build. Stage the x64 MSI in `dist` and the ARM64 MSI in `dist/arm64` on the signing machine. Keep their generated filenames. Sign once for the release.

```powershell
cargo xtask release-manifest --arch x64,arm64 --key E:\wisp-release-key\wisp-update.key --notes notes.md
```

Upload both MSIs and their checksums with the single `dist/latest.json` and `dist/latest.json.sig` pair. Check the [release inventory](security.md#release-inventory) for each target. For ARM64 alone, `--arch arm64` writes the pair in `dist/arm64`. A custom `--msi` path requires a single architecture.

## Upgrade

A newer MSI replaces the installed version; every Wisp MSI shares one upgrade code. Setup stops wispd and the engine first (`wisp shutdown`). Your settings, the engine distro with its images, containers and volumes, the docker context and the login entry stay. Installing the same version again replaces the install, which is useful for test builds. An older MSI refuses to install over a newer one.

## Uninstall

Remove Wisp in **Settings → Apps**, or run `msiexec /x Wisp-0.3.1-x64.msi`. Setup runs `wisp uninstall --keep-data --yes` before it deletes the files ([#61](https://github.com/arellak/Wisp/issues/61)), which:

- stops wispd and the engine
- removes the `wisp` docker context and switches docker back to the context it used before `wisp context use`, or to `default` when that one is gone
- takes Wisp's plugin folder out of `cliPluginsExtraDirs` and deletes the compose or buildx copies Wisp put into `%USERPROFILE%\.docker\cli-plugins`, but only while they are unchanged
- removes the `PATH` entry and the login entry (the `Wisp` value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`)

Setup then deletes the files under `%LOCALAPPDATA%\Wisp\bin`, the license texts, the Start Menu shortcut and `HKCU\Software\Wisp\Installer`.

It never touches Docker Desktop's files, its contexts (`desktop-linux`) or other WSL distros. A `wisp` context or a `wisp` distro that Wisp did not create stays as well.

### Removing the data

A silent uninstall cannot ask, so Setup keeps the data and a reinstall picks up where you left off:

- the `wisp` WSL distro and its disk under `%LOCALAPPDATA%\Wisp\distro`, with all images, containers and volumes
- logs and state under `%LOCALAPPDATA%\Wisp`, settings under `%APPDATA%\Wisp`

To remove them too, use one of these. **They delete every image, container and volume in Wisp's engine.**

- Before removing Wisp in Settings, run `wisp uninstall` in a terminal. It shows what it removes and asks you to type `UNINSTALL WISP`. `--yes` skips the question, `--keep-data` keeps the data. Then remove Wisp in Settings → Apps.
- Uninstall with the data in one step: `msiexec /x Wisp-0.3.1-x64.msi WISP_REMOVE_DATA=1`.
- After Wisp is gone: `wsl --unregister wisp`, then delete `%LOCALAPPDATA%\Wisp` and `%APPDATA%\Wisp`. Check first with `wsl -l -v` that `wisp` is the distro you mean.

`wisp uninstall` unregisters the distro only when its disk is in Wisp's folder, and deletes the data only after the distro is gone.

### Checking for leftovers

On a test VM, `cargo xtask uninstall-check` lists any Wisp distro, registry entry (`HKCU\Software\Wisp`, the MSI's registration, the login entry), user `PATH` entry, file (`%LOCALAPPDATA%\Wisp`, `%APPDATA%\Wisp`, the Start Menu shortcut) or docker setting (the `wisp` context, `currentContext`, `cliPluginsExtraDirs`) that is left, and fails when it finds one. It only reads. After an uninstall that kept the data, `--keep-data` accepts the distro and the data.

## Building the installer

The optional x64 package also includes the [offline Fast profile](fast.md#start-the-installed-profile). Build both guests from the same commit and version. Keep the release and per-worktree build requirements in [AGENTS.md](../AGENTS.md). For a local development MSI with the repository's placeholder key, run the following commands.

```powershell
cargo xtask build-distro
cargo xtask build-distro --fast-profile --fast-disk
cargo xtask package --with-fast --allow-placeholder-key -j 2
```

The Fast disk, archive, hash pair and PowerShell module go into `bin` beside the standard installation. The regular Wisp shortcut and upgrade identity are unchanged. Import the module explicitly to start Fast. The package checks both agent and runtime pairs, the offline inventories and the x64 network helper before building the MSI. The optional profile has its own home, and uninstalling the application does not remove that home.

For a standard installer with the committed release key, use the normal sequence.

```powershell
cargo xtask build-distro      # once: dist\wisp-distro-<version>.tar.gz
cargo xtask package -j 4      # -> dist\Wisp-<version>-x64.msi and .msi.sha256
```

`cargo xtask package`:

1. builds `wispd`, `wisp` and `wisp-gui` in release mode (`--no-build` reuses `target\release`)
2. runs `cargo xtask fetch-cli` for docker, compose, buildx and the credential helper
3. writes `THIRD_PARTY_NOTICES.md`: the programs in [installer/third-party.toml](../installer/third-party.toml) with their license texts fetched at their pinned tags, the Alpine packages read from the distro's apk database, and every Rust crate the shipped binaries link, with the license files each crate ships
4. stages the layout above in `.cache\package\stage` and generates `files.wxs` from it; [installer/wisp.wxs](../installer/wisp.wxs) holds the rest
5. builds the MSI with the WiX Toolset pinned in [installer/versions.toml](../installer/versions.toml)
6. validates it without installing anything (`--no-validate` skips this):
   - ICE validation through Windows Installer (`wix msi validate`); ICE61 and ICE91 are suppressed on purpose, see `xtask/src/package/wix.rs`
   - `wix msi decompile` and checks for the upgrade code, per-user scope, PATH entry, shortcut and the conditions of the custom actions
   - an administrative extraction (`msiexec /a`), which copies the files into `.cache\package\admin-image`, runs no custom action and registers nothing, compared with the stage byte for byte

**Tool choice.** The MSI is plain WiX source, built with **WiX Toolset 5.0.2**. Its nuget packages are downloaded into `.cache\downloads`, checked against their SHA256 and unpacked into `.cache\wix`, so no global install or `dotnet tool` is needed, only a .NET runtime 6 or later. WiX 5 is the last release under the plain MS-RL; WiX 6 and later add the Open Source Maintenance Fee EULA. `cargo-wix` drives the older WiX 3 and adds nothing that the xtask does not already do. WiX is a build tool and not a Rust dependency, so `cargo deny` is unaffected. The MSI contains WiX's dialog definitions and its `WixUtilCA` custom action DLL (for running `wisp.exe` without a console window); both are listed under MS-RL in `THIRD_PARTY_NOTICES.md`.

## Manual test plan (needs the owner's go-ahead)

Installing changes the user `PATH`, `%LOCALAPPDATA%` and the registry, so agents only build and validate the MSI. Run these on a test VM, or on the dev machine after the owner agrees. Save the `config.json`, the Run key and the user `PATH` first:

```powershell
Copy-Item $env:USERPROFILE\.docker\config.json $env:TEMP\config.json.before
reg export HKCU\Software\Microsoft\Windows\CurrentVersion\Run $env:TEMP\run.before.reg
[Environment]::GetEnvironmentVariable('Path', 'User') | Set-Content $env:TEMP\path.before.txt
```

1. **Install.** Double-click the MSI, with logging: `msiexec /i Wisp-0.3.1-x64.msi /l*v $env:TEMP\wisp-install.log`. Expect a SmartScreen warning and no UAC prompt. The options page shows that WSL is ready; leave the context option on and autostart off; finish with **Open Wisp** checked.
   - `%LOCALAPPDATA%\Wisp\bin` holds the files listed above; Start Menu has **Wisp**.
   - In a **new** terminal: `where.exe docker` lists `%LOCALAPPDATA%\Wisp\bin\docker.exe` (after any system `PATH` entry), `docker context show` prints `wisp`, `docker compose version` and `docker buildx version` print the pinned versions, `docker run --rm hello-world` works.
   - `config.json` lists the plugin folder in `cliPluginsExtraDirs`, a `config.json.wisp-backup-<time>` backup exists, and `%USERPROFILE%\.docker\cli-plugins` is unchanged.
   - The Run key has no `Wisp` value.
2. **Autostart.** Run the same MSI again with `WISP_AUTOSTART=1` (`msiexec /i ... WISP_AUTOSTART=1`). The Run key has `Wisp` = `"%LOCALAPPDATA%\Wisp\bin\wispd.exe" --background`, and `wisp autostart status` agrees. After signing out and in, wispd runs with only the tray.
3. **Upgrade.** Install a newer verified MSI while wispd runs. Check that one Wisp entry remains in Installed apps, the Run value and the selected context stay, earlier images remain and `docker --context wisp run --rm hello-world` works. Record any files-in-use or restart prompt.
4. **No WSL.** On a VM without WSL, expect a notice on the options and final pages. The MSI must install without elevation or changing Windows features. Select **Start engine** in the tray. Check that the Dashboard offers **Install WSL…** only for missing WSL. Cancel the confirmation and verify there is no elevation prompt. Retry and cancel Windows elevation, then retry and approve it. Expect a manual restart instruction. Restart the VM, start the engine again and verify the distro imports and `hello-world` runs.
5. **Uninstall.** Remove Wisp in Settings → Apps. `%LOCALAPPDATA%\Wisp\bin`, the license files, the shortcut, the `PATH` entry and the Run value are gone; `%LOCALAPPDATA%\Wisp\distro` and `wsl -l` still show the `wisp` distro; `HKCU\Software\Wisp\Installer` is gone. `docker context show` prints the context from before step 1. `cargo xtask uninstall-check --keep-data` passes.
6. **Uninstall with data.** Install again, run `docker run --rm hello-world`, then `msiexec /x Wisp-0.3.1-x64.msi WISP_REMOVE_DATA=1`. `wsl -l` has no `wisp`, and `cargo xtask uninstall-check` passes. Also try `wisp uninstall` (type the phrase) before removing Wisp in Settings.
7. **Automatic update.** Install release N, publish release N+1 with `latest.json` and `latest.json.sig`, and wait for the check (or press **Check now** in Settings → About). The app shows **Wisp N+1 is available**; install it with a container running. Expect the containers warning, no UAC prompt, the app closing and wispd coming back as N+1 with the engine running and the data kept. Replace one byte of the uploaded MSI or manifest and check again: the app shows the rejection and offers nothing.
8. **Rollback.** Publish an N+1 whose engine fails to start (for example a distro tarball whose dockerd exits), update to it, and start the engine. The app offers **Go back to N**; confirm, and expect N installed with the data kept.
9. **Restore.** Compare `config.json`, the Run key and the user `PATH` with the saved copies, and restore them if needed.

### Walk the user guide on a clean Windows 11 VM

Record the Windows and WSL versions, the MSI version and SHA256, and the result of each step. A table inspection alone cannot verify the installed account, elevation prompts or first engine import.

1. Follow [Getting started](guide/getting-started.md) from a fresh standard account. Check the user and system paths separately, one Start Menu shortcut, one Installed apps entry and the context and login choices. Verify `hello-world` in a new terminal. Repeat from a clean snapshot with the context option cleared.
2. Follow [Switching from Docker Desktop](guide/switching-from-docker-desktop.md) using a disposable second Docker API engine (`wisp-test-*`) as the source. Add `--from <source-endpoint>` to **every** migration command and use synthetic settings and credentials. Use distinct test pipes and a temporary `WISP_HOME`. Keep the source selected while verifying the destination commands.
3. Use a stopped standalone container named `pg` with a known file in an anonymous volume. Preview `--container pg --dry-run`, run the selection, and verify that the Wisp copy is stopped and contains the file. Repeat with a fixture from before [GH-170](https://github.com/arellak/Wisp/issues/170) that has a recorded copy with an empty replacement volume. Check that the plan identifies it. Follow the repair steps, then verify the mounted data, the unchanged source and an unrelated destination volume.
4. Follow [Troubleshooting](guide/troubleshooting.md). Check `wisp doctor`, its JSON output and the diagnostics bundle path. Keep the bundle local. Record mismatches and restore the VM snapshot.
