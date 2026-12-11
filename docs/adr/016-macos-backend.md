# ADR-016: macOS engine backend

- Status: Proposed. Requires a native Mac boot and host Docker API trial before acceptance.
- Issue: [#70](https://github.com/arellak/Wisp/issues/70)
- Evidence: [macOS engine host study](../research/macos.md)

## Context

The [platform contract](007-platform-abstraction.md) keeps the agent, Docker relay and lifecycle policy shared. The [VM backend decision](013-vm-backend.md) calls for reusable boot, file, networking and transport components. Apple Silicon is the first acceptance target.

## Proposed decision

Implement the VZ lifecycle in Rust inside `wisp-platform::macos` using objc2-virtualization. Keep all framework objects on their owning queue. Return typed errors to the supervisor and keep FFI inside the platform module. Use native direct Linux boot, an initramfs, a replaceable Alpine system image and a persistent data disk. Use vsock for control, Docker streams and host forwarding. Start with VZ NAT and approved virtiofs shares. Provide a private Unix socket and a per-user launch agent. Stop the VM at idle.

This avoids an additional VM manager and keeps the [language choice](015-implementation-language.md). It requires Mac-specific handling of callbacks, entitlements, memory pressure, file events and signed distribution. Revisit the bindings if the boot trial exposes a blocker. An external vfkit trial can distinguish guest image failures from binding failures.

## Implementation sequence for [#71](https://github.com/arellak/Wisp/issues/71)

| Order | Work | Completion check |
| --- | --- | --- |
| 1 | Pin native kernel, modules, initramfs and rootfs for each architecture | Boot to agent readiness on Apple Silicon and Intel with matching source notices |
| 2 | Implement `EngineHost` and `DiskControl` | Install, upgrade, rollback, stop and restart preserve a named volume |
| 3 | Implement `Transport` and `Endpoints` | Host `docker ps`, hello-world and interactive exec work over the private context |
| 4 | Implement `HostPaths` and directory grants | Compose bind mounts work, escapes fail and the event matrix is recorded |
| 5 | Reconcile port forwarding and gateway names | TCP, UDP, host access, collisions and teardown pass |
| 6 | Implement `ResourceControl` and pressure response | Report actual host footprint, reclaim behavior, idle stop and lazy restart |
| 7 | Integrate the launch agent, menu bar, Slint GUI and CLI | GUI exits on close and the daemon survives until quit |
| 8 | Sign, notarize and package both architectures | Clean install, update and removal work without changing unrelated contexts |

Steps 1–3 are the prototype gate. Start 4–6 once the host API works. Require the complete acceptance run before shipping.
