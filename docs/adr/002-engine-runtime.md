# ADR-002: Engine runtime: dedicated WSL2 distro running upstream Moby

- Status: Accepted (2026-12-11)
- Issue: [#3](https://github.com/arellak/Wisp/issues/3)

## Context
Docker Desktop for Windows runs the Docker engine in WSL2 distros (`docker-desktop`, formerly also `docker-desktop-data`). Its host side is a stack of Electron, Go and .NET processes that stays resident and uses a lot of RAM even when no container runs. Wisp's goal is the same developer experience with a fraction of the resources (#10). The owner decided not to rewrite the engine.

## Decision (owner, 2026-12-11)
- Wisp registers its **own WSL2 distro named `wisp`**. Inside it, **upstream Moby** runs unchanged: `dockerd`, `containerd`, `runc`, `docker-proxy` and `docker-init`. The Docker Engine API is therefore 100% compatible by construction.
- Wisp's Rust code is the **host side**:
  - engine lifecycle (start, stop, lazy start, idle shutdown)
  - Docker API relay to a Windows named pipe, with Windows path translation
  - resource caps and memory reclaim
  - tray, GUI and CLI
  - migration from Docker Desktop
- The distro image is defined in ADR-010 (#19).
- Wisp never touches Docker Desktop's distros, except read-only access during migration (#57).

## Alternatives considered
- Own VM through the Host Compute Service: more control over the kernel, memory, disk and crash domain, but much more work. It needs only the Virtual Machine Platform feature and also runs on Windows Home, but creating a VM needs admin, so it requires a privileged broker service. [ADR-013](013-vm-backend.md) keeps WSL2 for the MVP and adds this as an opt-in backend later.
- A Rust reimplementation of the engine on top of containerd or youki: years of work before reaching parity. Rejected for now.
- Running the engine in a user's existing distro (e.g. Ubuntu): no isolation, and it breaks the user's distro.

## Consequences
- WSL2 is a hard prerequisite (Windows 10 22H2+ or Windows 11). The installer checks for it (#58).
- All distros share one WSL2 VM and kernel. That limits how resources can be capped per distro (#33, #34).
- Engine updates mean bumping the pinned Moby version in `distro/` and shipping a new rootfs (#22, #60).

## Related
- Related: [#19](https://github.com/arellak/Wisp/issues/19) (distro image), [#17](https://github.com/arellak/Wisp/issues/17) (transport), [#33](https://github.com/arellak/Wisp/issues/33) (per-distro limits), [#34](https://github.com/arellak/Wisp/issues/34).
