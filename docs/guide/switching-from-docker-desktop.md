# Switching from Docker Desktop

`wisp migrate` copies images, named volumes and some settings from Docker Desktop's engine into Wisp. It only reads from Docker Desktop. It never modifies or deletes Docker Desktop's data, and it does not uninstall Docker Desktop.

## Before you start

- **Do not update Docker Desktop before migrating.** Newer versions convert their storage on update and can switch to the containerd image store, which hides the images you already have.
- **Start Docker Desktop**, with Linux containers. Wisp reads from its running engine on `npipe:////./pipe/dockerDesktopLinuxEngine`.
- **Install Wisp** ([Getting started](getting-started.md)). `wisp migrate` starts Wisp's engine itself if it is stopped.
- **Check the destination.** Run `wisp context show` and `docker context ls`. If the `wisp` context is missing, `wisp context use wisp` creates and selects it. The commands below use `--context wisp` when inspecting or changing the new copy.
- **Check free space.** The copy goes into Wisp's engine disk, under `%LOCALAPPDATA%\Wisp` unless `wisp disk move` put it elsewhere. The plan shows how much space it needs, and the run refuses to start when the drive that holds the disk has too little.
- **Pause heavy work.** Both engines share one WSL VM. In one real run, Docker Desktop stopped answering during a large copy, most likely from memory pressure. A re-run finished the rest (see [Resume after a failure](#resume-after-a-failure)).

## See the plan first

When Wisp detects Docker Desktop and no previous migration has copied an item, the Dashboard offers **Migrate from Docker Desktop**. You can also review a plan from the terminal.

```powershell
wisp migrate --dry-run
```

The dry run starts Wisp's engine if needed to read both inventories. It prints a plan and exits without copying data or applying settings. The plan includes

- each image and volume, and whether it is copied, tagged or skipped, with the reason;
- standalone containers, which you can opt to recreate stopped, and Compose projects to start separately;
- the settings that move, the ones it only suggests, and the ones Wisp has no counterpart for;
- warnings, such as volumes in use by running containers;
- the space needed and the free space on the drive.

Add `--json` for machine-readable output.

## Migrate

```powershell
wisp migrate
```

It prints the same plan and asks `Migrate now? Docker Desktop's data is only read. [y/N]`. Pass `--yes` to skip the question, for example in a script. Without a terminal and without `--yes`, it refuses to run.

At the end it prints a summary and a list of next steps: logins, the docker context, containers to recreate and Compose commands to run. The exit code is 1 if any item failed.

### Choose what to copy

All tagged images and all named volumes are selected by default.

| Option | Effect |
|---|---|
| `--image <REF>` | Only this image (`repo:tag` or ID). Repeat for more. |
| `--volume <NAME>` | Only this volume. Repeat for more. |
| `--container <NAME>` | Recreate this standalone container on Wisp, stopped. Repeat for more. Image and volume selections are separate. |
| `--containers` | Recreate all eligible standalone containers, stopped. Use this or `--container`. |
| `--no-images` | Leave all images out |
| `--no-volumes` | Leave all volumes out |
| `--no-settings` | Skip engine and resource settings |
| `--keep-creds-store` | Preserve the Docker CLI's `credsStore` and per-registry `credHelpers` entries. This choice is independent of `--no-settings`. |
| `--include-dangling` | Also copy untagged images |
| `--include-anonymous` | Also copy anonymous volumes that no recreated container uses |
| `--include-in-use` | Also copy volumes that running containers use |
| `--overwrite` | Replace volumes that already exist on Wisp, move tags that Wisp has on other images, and replace a container copy an earlier run created without its data (below) |
| `--fresh` | Forget what earlier runs recorded and start over |

Example: copy two images and one volume, nothing else.

```powershell
wisp migrate --image postgres:17 --image node:22 --volume pgdata --no-settings --keep-creds-store
```

## What is copied

| Item | Copied? | Notes |
|---|---|---|
| Tagged images | Yes | Streamed from Docker Desktop into Wisp. Images Wisp already has are skipped, or only get their missing tags. |
| Untagged (dangling) images | Only with `--include-dangling` | |
| Docker Desktop's own images | No | Images of Docker Desktop itself, such as its Kubernetes and extension images |
| Named volumes | Yes | Name, labels and driver options, plus the data with owners and modes. Both sides are checksummed. |
| Anonymous volumes | Only with `--include-anonymous`, or when a recreated container uses them | |
| Volumes in use by running containers | Only with `--include-in-use` | See below |
| Selected `daemon.json` settings | Yes | Into `[docker.daemon]` in Wisp's config |
| Manual proxy settings | Yes | Into `[docker.daemon]` as `proxies` |
| Memory, swap, CPUs | Suggested only | Applied only when Docker Desktop used the Hyper-V backend; it ignored them on WSL 2 |
| "Start when you sign in" | Suggested only | Set it with `wisp autostart on` |
| Standalone containers | Only with `--containers` or `--container <name>` | Recreated on Wisp, stopped (below) |
| Compose projects | No | Listed with the command to run (below) |
| Networks, build cache | No | |
| Registry logins | No | See [Credentials](#credentials) |
| Docker context | No | Run `wisp context use` |
| Kubernetes, Windows containers, TCP port 2375, WSL integration | No | Wisp has no counterpart; the plan says so |

### `daemon.json` settings

Wisp reads Docker Desktop's `daemon.json` from `%USERPROFILE%\.docker\daemon.json`. These keys move into `[docker.daemon]` after Wisp validates them:

`registry-mirrors`, `insecure-registries`, `allow-nondistributable-artifacts`, `builder`, `features`, `dns`, `dns-search`, `dns-opts`, `default-address-pools`, `bip`, `fixed-cidr`, `fixed-cidr-v6`, `ipv6`, `mtu`, `log-driver`, `log-opts`, `log-level`, `default-ulimits`, `default-shm-size`, `max-concurrent-downloads`, `max-concurrent-uploads`, `max-download-attempts`, `shutdown-timeout`, `live-restore`, `proxies`, `labels`, and `experimental` and `debug` when they are `true`.

For `registry-mirrors`, `insecure-registries`, `dns`, `dns-search` and `dns-opts`, the lists are merged with what Wisp already has. For other keys that Wisp already sets, Wisp keeps its own value and the report says so. Keys Wisp manages itself (such as `hosts`, `data-root` or `storage-driver`) are reported with the reason and not copied. Credentials inside proxy URLs never appear in the output.

Some daemon settings need an engine restart. The report then says to run `wisp restart`.

To read the settings from other files, pass `--desktop-settings <PATH>` (default `%APPDATA%\Docker\settings-store.json`, else `settings.json`) or `--daemon-json <PATH>`.

## Volumes that are skipped

**In use.** A volume that a running Docker Desktop container uses is skipped by default, because the copy may be inconsistent, especially for databases. Stop the container in Docker Desktop and run `wisp migrate` again. Or pass `--include-in-use` and accept the risk.

**Anonymous.** Volumes that Docker created without a name (a 64-character hex ID) are usually left over from old containers. They are skipped unless you pass `--include-anonymous`. A real Docker Desktop install can have many of them. An anonymous volume that a container you recreate keeps its data in is copied anyway; see [Standalone containers](#standalone-containers).

**Other reasons**, each shown in the plan:

- *A volume of this name exists on Wisp:* pass `--overwrite` to replace it.
- *Driver keeps its data outside the engine:* volumes of drivers other than `local` hold no data in the engine to copy.
- *Mounts a device instead of holding data:* a `local` volume with mount options, such as a bind or network mount. Create it on Wisp by hand.
- *The source has no image to read it through:* Wisp reads a volume through a helper container that is created but never started, and it never adds an image to Docker Desktop for that. Pull any small image into Docker Desktop, such as `busybox`, and run again.

Helper containers are removed at the end of each item, at the start of the next run and on Ctrl+C.

## Resume after a failure

Run the same command again:

```powershell
wisp migrate
```

Wisp records each finished item in `%LOCALAPPDATA%\Wisp\migration\state.json`. A new run skips what is done, retries what failed and copies a half-written volume again from the start. It never creates duplicates.

- **Ctrl+C** stops the run and removes the helper containers. Run `wisp migrate` again to continue.
- **Docker Desktop stopped answering** (connection errors, HTTP 500): restart Docker Desktop, then run `wisp migrate` again.
- **"another `wisp migrate` is running":** only one run at a time is allowed. Wait for it to finish.
- **"the migration state is damaged"** or **"belongs to another pair of engines":** pass `--fresh` to start over. Items already on Wisp are still recognized and skipped.

## Credentials

Registry logins are not copied, and Wisp never reads their secrets. What you need to do depends on `credsStore` in `%USERPROFILE%\.docker\config.json`. The migration's next steps tell you which case applies.

- With **`desktop`**, the CLI migration normally backs up the Docker config and switches `desktop` helper entries to `wincred`. Check the plan first. Use `--keep-creds-store` to skip this change, including when you select `--no-settings`. If you keep the Desktop helper, switch it before removing Docker Desktop. Run `docker login` for any registry that asks again.
- **`wincred`:** logins stay in Windows Credential Manager and keep working.
- **Another helper** (such as `ecr-login` or `gcloud`): keeps working while `docker-credential-<name>.exe` is on `PATH`. If it lives in Docker Desktop's `resources\bin` folder, install it separately before you uninstall Docker Desktop.
- **No helper:** logins stored in `config.json` itself keep working.

`wisp doctor` checks this as *Credential store*.

## Containers and Compose projects

Images and volumes are migrated, so recreating containers is quick.

- **Compose projects:** the next steps list each project with the command to run and its working directory, for example:

  ```powershell
  cd C:\Users\alice\src\shop
  docker --context wisp compose -p shop -f "C:\Users\alice\src\shop\compose.yaml" up -d
  ```

- **Standalone containers** are recreated stopped. Preview the selection with `wisp migrate --container pg --dry-run`. Check the image, volume and settings selections before removing `--dry-run`. Inspect the result with `docker --context wisp inspect pg`, then use `docker --context wisp start pg`. Wisp lists skipped containers so you can inspect the originals and recreate them manually. See [Standalone containers](#standalone-containers) for their data.

### Standalone containers

A recreated container gets the data of every volume it mounts. Files in its writable layer, outside volumes, are not copied.

- **Anonymous volumes.** Many images declare a `VOLUME`, such as `postgres` for `/var/lib/postgresql`, so a container started without `-v` keeps its data in an anonymous volume. When you recreate such a container, its anonymous volumes are copied under the same name, also without `--include-anonymous`, and the plan shows them as `copy <id> <size>, used by <container>`. The copy on Wisp mounts them by name at the same path, so Wisp does not create a new, empty volume for it. Several containers that share one anonymous volume share the copy as well.
- **A volume that is not copied** makes the container skipped, with the reason, instead of recreating it with empty data: the volume is left out (`--no-volumes`, or `--volume` without its name), a running container uses it (stop that container in Docker Desktop, or pass `--include-in-use`), or it cannot be copied at all (another driver, or a bind or network mount). A volume that already exists on Wisp is mounted as it is; `--overwrite` replaces it first.
- **A volume whose copy fails** during the run also skips the container. Run `wisp migrate` again.
- **Its image.** The copy is created from the very image the container runs. When Wisp has the container's tag on another image, or Docker Desktop moved the tag to a newer image after the container was created, the container is skipped with the image's ID, unless Wisp has that image under its ID. Copy that image (`--image <ID>`, with `--overwrite` if Wisp has its tag on another image) and run again.

#### Containers recreated without their data

Wisp versions before the fix for [#170](https://github.com/arellak/Wisp/issues/170) recreated such containers with a new, empty anonymous volume, and the migration record marks them as done. The plan now lists them as `an earlier run recreated it as <name> without its data in volume <id>`. Two ways to repair one, here for a container named `pg`:

Stop the copy on Wisp first (`docker --context wisp stop pg`), and stop the original in Docker Desktop, so its volume is not in use.

1. Remove the copy on Wisp and recreate it. `docker rm` without `-v` keeps the copy's volumes:

   ```powershell
   docker --context wisp rm pg
   wisp migrate --container pg --no-images --no-settings --keep-creds-store
   ```

   Wisp sees that its earlier copy is gone and creates it again, with its data. Volumes that are not on Wisp yet are copied too; add `--volume <id>` to copy only the container's volume.
2. Let Wisp replace the copy: pass `--overwrite`. Wisp removes the copy only if it is stopped and is still the container the earlier run created, and keeps its volumes. `--overwrite` also replaces every other volume that exists on Wisp under a Docker Desktop volume's name, so limit the run to the container's volume (its ID is in the plan):

   ```powershell
   wisp migrate --container pg --dry-run
   wisp migrate --container pg --volume <id> --no-images --no-settings --keep-creds-store --overwrite --dry-run
   wisp migrate --container pg --volume <id> --no-images --no-settings --keep-creds-store --overwrite
   ```

Either way the volume the copy had before stays on Wisp. Inspect the new container's mounts with `docker --context wisp inspect pg --format '{{json .Mounts}}'`. Confirm that the expected volume is mounted and the application can read its data. `docker --context wisp volume ls --filter dangling=true` may list unrelated volumes too. Keep any volume whose contents or previous owner you are unsure of.

## Switch the docker context

The migration does not change your docker context. Switch it when you are ready:

```powershell
wisp context use
```

Docker Desktop's context is usually `desktop-linux` or `default`; `docker context ls` lists them. To use Docker Desktop for one command, pass `--context` with its name.

Docker Desktop can reset `currentContext` in `config.json` when it starts **or quits**. It can also change `credsStore` at startup. If `docker ps` suddenly shows different containers or cannot find the `docker_engine` pipe, check which context Docker uses.

```powershell
wisp context show
docker --context wisp ps
```

The second command uses Wisp for that command only. If Wisp previously selected its context and the selection has changed, `wisp doctor` and the tray warn you. Wisp leaves your selection alone. To switch back, run `wisp context use wisp`. If `wisp context show` reports `DOCKER_HOST` or `DOCKER_CONTEXT`, check that override first. It takes precedence over the saved selection.

## Running both side by side

Wisp and Docker Desktop can both be installed. Wisp uses its own pipe (`wisp_engine`) and its own context. Running both engines at the same time has costs:

- **Memory.** Both engines run in the same WSL VM and both use memory. Wisp shows a notification when it sees Docker Desktop's backend running.
- **Ports.** Both engines publish container ports on Windows `localhost`. Two containers that publish the same port conflict.
- **Shared WSL network.** In WSL's default NAT mode, all WSL 2 distros share one Linux network namespace. Both engines create bridges, forwarding settings and firewall rules there, and they can conflict. Wisp cannot safely undo the other engine's rules, and some state stays until the WSL VM exits. For predictable networking, run one engine at a time. See [config.md](../config.md#sharing-the-wsl-network-with-docker-desktop) and [#98](https://github.com/arellak/Wisp/issues/98).
- **The default pipe.** Tools that ignore docker contexts connect to `\\.\pipe\docker_engine`, which Docker Desktop serves while it runs. See [Tools that ignore docker contexts](faq.md#tools-that-ignore-docker-contexts).
- **Default WSL distro.** If Docker Desktop's `docker-desktop` distro is your default WSL distro, `wsl` without `-d` opens it. Pick your own with `wsl --set-default <distro>`.

`wisp doctor` reports a running Docker Desktop, the owner of `docker_engine` and the context docker uses.

To keep Docker Desktop installed but out of the way: quit it, and turn off *Start Docker Desktop when you sign in* in its settings.

## Uninstalling Docker Desktop

Wisp never uninstalls Docker Desktop. When your containers run on Wisp:

1. Check that the images and volumes you need are on Wisp: `docker --context wisp images` and `docker --context wisp volume ls`.
2. Uninstall Docker Desktop in *Settings > Apps > Installed apps*. **This deletes its WSL distros `docker-desktop` and `docker-desktop-data` with every image, container and volume in them, including the ones you did not migrate.**
3. If `credsStore` in `%USERPROFILE%\.docker\config.json` is `desktop`, change it to `wincred` and log in again where needed ([Credentials](#credentials)).
4. Run `wisp doctor`.

## Migrating from another engine

`--from` takes any Docker host, for example another engine's named pipe or TCP address:

```powershell
wisp migrate --from npipe:////./pipe/<name> --dry-run
wisp migrate --from tcp://<host>:<port> --dry-run
```

The source must run Linux containers and must not be Wisp's own engine.
