# ADR-006: Docker endpoint: own wisp_engine pipe and wisp docker context

- Status: Accepted (2026-12-11)
- Issue: [#7](https://github.com/arellak/Wisp/issues/7)

## Context
Docker clients on Windows connect to `npipe:////./pipe/docker_engine` by default. Docker Desktop owns that pipe. Many users keep Docker Desktop installed while they try Wisp (#12), so two engines must be able to coexist.

## Decision
- wispd serves the Docker Engine API on **`\\.\pipe\wisp_engine`**, with an ACL limited to the current user.
- Wisp creates a docker context **`wisp`** (`host=npipe:////./pipe/wisp_engine`) and, with the user's consent at install or first run, makes it current. `docker` and `docker compose` then work unchanged.
- Optional setting "Serve the default Docker pipe": wispd also listens on `\\.\pipe\docker_engine`, but only while no other process owns that pipe. This is for tools that ignore contexts (some IDE plugins, Testcontainers). It is off by default when Docker Desktop is installed.
- Wisp never listens on TCP (no `tcp://localhost:2375`).

## Optional default pipe ([#89](https://github.com/arellak/Wisp/issues/89))

The opt-in setting `docker.serve_default_pipe` defaults to false. Restart wispd after changing it. The daemon binds `wisp_engine` first. Only the standard instance may then try `docker_engine`. A custom home, endpoint, Docker pipe, distro or bundle suppresses this additional listener.

Both listeners use the same local-only, current-user security descriptor and the same relay, activity counter and lazy-start policy. Creation of the first pipe instance is atomic with checking ownership. If another server owns the name, Wisp logs a warning, keeps its own pipe and makes no further attempt until wispd restarts. Wisp never disconnects the other server. While Wisp owns the default pipe, quit wispd before starting Docker Desktop. Use `wisp doctor` to see which process owns it.

## Alternatives considered
- Always taking over `docker_engine`: this conflicts with Docker Desktop and fails when it is running.
- TCP on localhost: any local process and browser could reach it (known Docker API attack surface).

## Consequences
- Tools that hard-code `docker_engine` need the optional setting or `DOCKER_HOST`. This is documented in #62.
- `wisp doctor` (#30) reports which context is active and who owns `docker_engine`.

## Related
- Implemented by [#26](https://github.com/arellak/Wisp/issues/26), [#29](https://github.com/arellak/Wisp/issues/29). Related: [#12](https://github.com/arellak/Wisp/issues/12).
