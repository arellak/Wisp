# Dependency volumes and archive builds

Both commands belong to the [experimental fast profile](fast.md). The examples assume an active PowerShell session with `Start-WispFast`.

## Keep busy directories on the Linux disk

For a project bound from Windows into `/app`, give a service's dependency and package cache directories their own Linux volumes. In the [existing WSL experiment](research/bind-mounts.md#2-npm-install-speed), the median `npm ci` time fell from 19.3 s to 5.6 s when `node_modules` moved to a named volume. Those results describe the storage layout. The new helper has no timing results yet.

```powershell
$override = Invoke-WispFast compose-cache web /app/node_modules /root/.npm
if ($LASTEXITCODE -ne 0) { throw 'No override generated' }
$override | Out-File -LiteralPath ./compose.fast.json -Encoding utf8 -NoClobber
Invoke-WispFast compose -f compose.yaml -f compose.fast.json config
```

`compose-cache [--no-copy] SERVICE TARGET [TARGET …]` prints a JSON override. The example saves it to a new file and previews the merged project. The generator never reads the project, makes a volume or changes a service. Check the preview before using the same two `-f` arguments for `up`. Compose [merges service mounts by target](https://docs.docker.com/reference/compose-file/merge/#unique-resources). Choose fresh cache paths and check the base project for mounts or data already there.

- Each service and target pair gets a stable key. The override leaves [volume naming](https://docs.docker.com/reference/compose-file/volumes/#name) to Compose, so the project name provides the outer scope. Use separate projects for unrelated checkouts.
- Supply 1–32 distinct, non-overlapping, absolute Linux directories with at least two components. Use ASCII letters, digits, dot, underscore and hyphen. Start the service name with a letter or digit. Paths with interpolation, traversal or sensitive system prefixes are rejected.
- The volume hides that directory in the Windows bind while the override is active. Windows tools will still see the Windows files. Rerun the project's normal dependency install when the lockfile changes. The helper does not invalidate stale packages.
- By default Docker can populate an empty volume with files from the **image**. Add `--no-copy` before the service name if the application initializes its own writable cache. Check directory ownership for non-root processes. The [Compose volume option](https://docs.docker.com/reference/compose-file/container-spec/#volumes) never clears an existing volume.
- Omit the override on the next service recreation to return to the original mounts. Volumes persist on disk-backed profiles. [Disposable engine storage](fast.md#disposable-engine-storage) loses volumes on engine stop.

## Build a prepared context directly

The integrated builder selects its own OCI executable. At startup Fast sets [`DOCKER_BUILDKIT_RUNC_COMMAND` in the pinned Moby version](https://github.com/moby/moby/blob/docker-v29.10.2/daemon/internal/builder-next/executor_linux.go#L50-L84) to `/usr/local/bin/crun` for the bundled `wisp-crun` and `crun` defaults. The variable is an upstream testing hook. Recheck it when upgrading Moby. Other runtime defaults keep the builder's normal selection. The builder still creates its own execution environment for each `RUN` instruction, including the default network unless explicitly changed.

The [December suite](benchmarks/2026-12-13/README.md#image-builds-and-memory-after-the-build) recorded a median 0.85 s full cache hit on an otherwise empty engine. That interval included Buildx startup and image export. If an archive is already available, the resident client can upload it to Moby's [integrated BuildKit backend](https://github.com/moby/moby/blob/docker-v29.10.2/daemon/internal/builder-next/builder.go#L328-L337) directly.

```powershell
Invoke-WispFast build-archive example/web:dev ./context.tar
Invoke-WispFast build-archive --no-cache --network none example/web:clean ./context.tar
```

In the [persistent disk measurements](benchmarks/2026-12-15-persistent/README.md#timing-the-engine-with-different-clients), three uncached local `RUN` steps took a median of **567 ms** with the second command and **1,198 ms** with default networking. Both include creating the archive and exporting the image. Only disable networking when the build can use local inputs. An [identical-input cache hit](benchmarks/2026-12-15-persistent/README.md#other-operations-from-the-same-suite) in the separate layer workload took 166 ms. Fresh layers and late edits took about 3% longer on this disk than on the previous Fast profile.

Use a trusted, stable, uncompressed tar file with a ustar header, final zero blocks and a `Dockerfile` at its root. The maximum size is 1 GiB. Every invocation uploads the file in chunks of at most 128 KiB and requests a fresh BuildKit solve with a [tagged local export](https://github.com/moby/moby/blob/docker-v29.10.2/daemon/internal/builder-next/builder.go#L398-L464). Only the engine decides which layers to reuse. Success prints the full image ID.

Put each optional flag once before the image tag. The [Moby build route](https://github.com/moby/moby/blob/docker-v29.10.2/daemon/server/router/build/build_routes.go#L40-L54) passes these [independent options to BuildKit](https://github.com/moby/moby/blob/docker-v29.10.2/daemon/internal/builder-next/builder.go#L353-L379).

- `--no-cache` requests a new execution of the build steps. It leaves existing cached results in place. The output is still loaded into the profile's local image store.
- `--pull` asks the engine to refresh base images. Registry access needs the profile's optional egress. This path supplies no credentials.
- `--network none` or `--network=none` disables the network for Dockerfile `RUN` instructions. Image resolution and remote source fetching are separate. Use the offline profile and local inputs when no traffic is permitted.

**The entire archive crosses the pipe.** Prepare it with only the files needed for this build. Exclude credentials, host dependencies and private files before archiving. The `build-archive` command never walks a source directory, filters files through `.dockerignore` or modifies the Dockerfile. For repeated builds, [keep stable layers early and cache package downloads](https://docs.docker.com/build/cache/optimize/). When comparing against a directory build, include archive preparation and verify equivalent inputs and outputs.

Use locally available bases for an offline profile. For a small directory try [`Invoke-WispFast build --no-cache -q -t demo:local .`](fast.md#quiet-local-builds). This form checks the context before submitting the build and can delegate to the bundled Docker CLI. For registries requiring credentials, build arguments, SSH, secrets, detailed progress or other Buildx options, use `Invoke-WispFast forward build …`. The archive command has no Buildx session, registry credentials or implicit fallback.

The client reads BuildKit's whole reply before reporting success, including errors inside HTTP 200 responses. The explicit archive command allows up to 190 seconds for the initial response, then 15 minutes for progress, 4 MiB per record and 128 MiB of progress in total. A lost or oversized reply can leave an image exported. Inspect the target tag before deciding whether to retry.
