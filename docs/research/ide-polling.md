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

## Recheck in a full IDE

1. Use a disposable Wisp instance with a unique pipe and separate Docker configuration. Select only that endpoint in a clean IDE profile. Enable lazy start and idle shutdown. Leave no containers running.
2. With the engine running, send a successful ping, stop the engine and leave wispd running. Confirm repeated pings leave it stopped. A new wispd has an empty cache.
3. Test one IDE at a time. Observe with the Docker view closed, then open it, connect and refresh. Record the version, action and first request shown by `wisp status` or `wisp logs --daemon`. A passive `GET /events` waits for a separate start.
4. Leave the view open for longer than the idle timeout, then repeat disconnected. Record whether list requests continue. A ping alone must allow idle shutdown. Check that an explicit container list still starts the engine after an idle stop.
