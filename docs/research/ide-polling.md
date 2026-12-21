# Docker requests from IDEs

Keep `engine.lazy_start = true` and `engine.start_at_login = false`. Classify requests by method and path. A container list requested by a background refresh needs the same live answer as an explicit refresh. An IDE may also invoke the same `docker.exe` as a terminal.

## Windows checks

These are component checks against the Wisp relay from `e2c5ce3` with the [GH-36](https://github.com/arellak/Wisp/issues/36) tray change. Each case used a fresh loopback listener and a simulated engine. A successful ping supplied the headers, then the upstream switched to stopped (`Availability::OnDemand`). The relay recorded the first request that called for a start.

| Client or control | Result |
|---|---|
| Ten `GET /_ping` requests | All returned `OK` from cache. No start. |
| VS Code Container Tools 2.5.3, Docker CLI 29.10.2 | The equivalent `docker container ls --all --no-trunc --format '{{json .}}' --size=false` sent a ping, then woke the engine with `GET /containers/json`. |
| IntelliJ IDEA 2025.3.1.1 Docker plugin | Connecting its Docker agent woke the engine with `GET /version`. Attaching an event listener and requesting the container list also produced `/events` and `/containers/json`. |

The installed VS Code extension registers a 60-second refresh timer after a resource view first becomes visible. Invoking its interval callback with mock views scheduled refreshes of containers, networks, images, volumes and contexts. The container view requested all containers. The test exercised the CLI operation separately. The IntelliJ check invoked the bundled agent with an isolated Docker endpoint. Neither check measures continuous polling in an open editor or the time to start WSL.

## Full VS Code profiles on Windows 11 x64

On 20 December 2026 we ran VS Code 1.151.0 with Container Tools 2.5.3 against the standard Wisp 0.3.1 package and Docker CLI 29.10.2. A test extension drove the Containers sidebar in a hidden editor window. Each run used fresh home, user-data and extension directories, a private Docker configuration and pipe, and a disposable WSL 2 engine with isolated networking and a 2 GiB limit. The first engine profile used USB storage and the second used local NVMe. We set the idle timeout to 15 seconds to see what happened between refreshes.

We primed Wisp with `docker ps` and stopped the engine. We sampled `wisp status --json` about once a second and checked each start against the daemon log. Both runs followed the same sequence.

| Editor state | Observed Wisp behavior |
|---|---|
| Extension activated, sidebar closed for 75 s | The engine stayed stopped. |
| Open Containers, refresh and leave it open for 88 s | The first `GET /containers/json` from the editor's Docker CLI started the engine. Wisp stopped it after about 16 s of idle time. A second list started it about 60 s after opening, followed by another idle stop. |
| Sidebar hidden again for 88 s | No request woke the stopped engine. |
| Editor closed, explicit `docker ps` | The first list after exit started the engine and succeeded in both profiles. |

With the default five-minute idle timeout, list requests every minute would keep an unused engine running. Try hiding Containers before disabling lazy start. These checks used an empty workspace with the default refresh settings. Workspaces with other extensions can differ.

## Regression test with a real guest

The [offline idle test](../../tests/integration/README.md#offline-bind-exec-and-terminal-checks) uses the standard engine and a pinned local Alpine root filesystem. Three runs on the same host measured warm `docker ps` medians of 1.34 s, 1.20 s and 1.27 s, each from three starts. Twenty simultaneous clients shared a single launch. Alternating GET and HEAD pings each second received HTTP 200 across the idle stop. The engine stayed stopped until an explicit list. A live or restarting container kept it running. An event subscription allowed it to stop after the log follower exited.

The earlier IntelliJ IDEA result covers only the bundled Docker agent. Testing the full Services view still needs an isolated Windows profile with the appropriate IDE license and consent. Configure the disposable Wisp connection before opening Services.

## Recheck in a full IDE

1. Use a disposable Wisp instance with a unique pipe and separate Docker configuration. Select only that endpoint in a clean IDE profile. Enable lazy start and idle shutdown. Leave no containers running.
2. With the engine running, send a successful ping, stop the engine and leave wispd running. Confirm repeated pings leave it stopped. A new wispd has an empty cache.
3. Test one IDE at a time. Observe with the Docker view closed, then open it, connect and refresh. Record the version, action and first request shown by `wisp status` or `wisp logs --daemon`. A passive `GET /events` waits for a separate start.
4. Leave the view open for longer than the idle timeout, then repeat disconnected. Record whether list requests continue. A ping alone must allow idle shutdown. Check that an explicit container list still starts the engine after an idle stop.
