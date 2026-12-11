# Windows containers on Windows hosts (GH-69)

**Recommendation — defer native engine management.** Keep the Windows client focused on Linux workloads in WSL. If users need both engines, support connecting to a separately provisioned Windows engine first. That proposal does not change the default installation or switch the running Linux engine.

## What the host needs

| Requirement | Consequence for Wisp |
| --- | --- |
| Containers feature | Microsoft lists Windows 10 and 11 Pro and Enterprise and Windows Server 2016 or later. A working WSL installation alone does not establish support. Check the edition and feature state before offering setup. |
| Hyper-V isolation | Requires Hyper-V. This is the default isolation mode for Windows containers on Windows client. Each container runs with its own kernel in a utility VM. Do not equate the Virtual Machine Platform prerequisite for WSL with the full Hyper-V feature. |
| Process isolation | Shares the host kernel. Compatibility depends on both the image and host builds. Use the Microsoft compatibility matrix to select a test image. Never silently change isolation to make an incompatible image start. |

Sources include Microsoft's [system requirements](https://learn.microsoft.com/en-us/virtualization/windowscontainers/deploy-containers/system-requirements), [host preparation](https://learn.microsoft.com/en-us/virtualization/windowscontainers/quick-start/set-up-environment) and [host/image compatibility matrix](https://learn.microsoft.com/en-us/virtualization/windowscontainers/deploy-containers/version-compatibility).

## Who owns the daemon

[Docker's binary installation guide](https://docs.docker.com/engine/install/binaries/#install-server-and-client-binaries-on-windows) documents registering `dockerd.exe` as a Windows service on Windows Server. Its desktop recommendation for Windows 10 and 11 is Docker Desktop. A standalone client-OS distribution would need its own support and servicing plan. Server installation instructions alone do not establish that support.

[Microsoft's daemon configuration guide](https://learn.microsoft.com/en-us/virtualization/windowscontainers/manage-docker/configure-docker-daemon) describes administrator access to the default named pipe and delegating access to a group. Installing features, managing a machine-wide runtime and granting access are administrator decisions. An unelevated per-user [wispd](../adr/003-process-model.md) can report the state of a configured endpoint and connect when authorized. It should never elevate at login, start a second privileged daemon on demand or proxy its administrative access to every Wisp user. Keep Windows images, networks, volumes and service lifetime independent of WSL.

## Selecting an engine

Keep the existing [Linux endpoint](../adr/006-docker-endpoint.md). A future administrator-managed Windows service could expose a dedicated local pipe with restricted access. Only create a new context after verifying that endpoint reports a Windows engine and obtaining the user's consent. Preserve existing context names and the user's current selection.

| Proposed command | Endpoint |
| --- | --- |
| `docker --context wisp ps` | `npipe:////./pipe/wisp_engine` |
| `docker --context wisp-windows ps` | `npipe:////./pipe/wisp_windows_engine` |

These are [per-command context selections](https://docs.docker.com/engine/manage-resources/contexts/). A missing or denied Windows endpoint should produce an error. Never fall back to Linux or Docker Desktop. The Windows path must bypass Linux mount translation, guest gateway rewriting and WSL lifecycle actions.

This is a documentation review. No features or services were installed. Revisit with a supported distribution plan and a test machine for each proposed host edition. Verify allowed and denied users, concurrent Linux and Windows workloads, image compatibility, reboot and removal without touching the other engine.
