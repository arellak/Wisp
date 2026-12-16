# ADR-018. Isolated WSL performance profile

**Proposed on 2026-12-15** for [#310](https://github.com/arellak/Wisp/issues/310). The experiment needs correctness and performance evidence before any default changes.

## Context

The [December measurements](../benchmarks/2026-12-13/README.md#starting-using-and-removing-a-local-container) put several Windows CLI invocations over 100 ms. The [runtime investigation](https://github.com/arellak/Wisp/issues/306) separates three costs.

1. Creating a client process can dominate a short engine request.
2. Launch serialization and forced teardown can dominate work in the shim.
3. Starting a Docker container includes storage, identity, network, logging and event work even when its command is short.

[ADR-002](002-engine-runtime.md) and [ADR-006](006-docker-endpoint.md) retain upstream Moby and the standard context for ordinary use. [ADR-012](012-resource-limits-and-reclaim.md) governs resource scope. Keep both existing setups and all installed data intact.

## Proposed experiment

Give a developer an explicit [fast profile](../fast.md) with a new WSL distro, private disk, endpoint pair, per-profile Docker configuration and network namespace. A startup carrier can report the installed release and become the agent in the same WSL process after host authorization. Validate the release before launching or replacing the guest. Keep the kernel and resource policy of WSL. Allow optional outbound networking only through an explicitly packaged userspace helper.

Keep one Rust client per shell. Reuse authenticated local pipes, read live engine state, implement a small command grammar and delegate unsupported Docker calls to the bundled client before mutation. Keep the account, daemon and endpoint checks in force. Distinguish an unknown outcome from a request that was never submitted. A grouped operation has independent results.

For x64 Fast bundles only, try the Rust toolchain's `rust-lld` and static musl for the agent and shim. This is a scoped experiment under [ADR-008](008-toolchain-and-crates.md). The [memory comparison](../benchmarks/2026-12-15-peer/README.md#agent-memory) measured resident growth across short-lived workers even with stable live allocation counts. Keep the existing Zig cross-build for ordinary bundles and ARM64, and the same ELF validation for every builder. No linker configuration should escape the child Cargo process.

Separate the supervisor choice from the OCI program. The candidate pairs the Wisp shim with crun. The alternatives remain individually selectable. Preserve the OCI spec and Docker object lifecycle. Bound parallel exec launches and never reap a helper whose launch is still in progress. Skip forced deletion only when the init exit was observed and its private group is proven empty. A crun reservation identifies the exact leaf for incomplete creation recovery.

Provide a separate short-task method for users who opt out of the Docker object lifecycle. Import bounded native images via Docker's public API. Deny privilege, general network access, host paths and runtime options. Pin immutable lower layers while in use. Give each invocation its own process tree, namespace set, scratch layer, resource limits and cleanup. The guest owns the cache and journal. Inconclusive cleanup disables further submissions until recovery. The host tracks active jobs for idle shutdown and enforces machine policy.

Keep the original tasks offline. A separate versioned request can grant IPv4 TCP client access to one explicitly chosen port on the private Fast engine's loopback. A disposable network namespace exposes the relay on one address. Compare a local address on loopback with two namespaces separated by a private bridge and virtual Ethernet pair. Neither has a default route or a shared task network. The agent binds the listener in a dedicated thread and opens the destination socket in the engine's private network. Keep at most one unused network of each kind with no listener or process. Never return used namespaces to the reserve. Await connection shutdown, link deletion, workspace removal and any network preparation before replying. Drop all spare descriptors on prune and shutdown. An ordinary failure while preparing the next unused network leaves a cold miss.

Keep disk persistence as the default. For disposable workloads accept a new profile with an explicit combined size limit for Docker and containerd on tmpfs. Validate the choice in the shell, host and agent. Enter the private mount namespace first and reject populated backing directories. Never change durability settings on a disk-backed profile. Select the bundled crun for integrated builds in crun profiles and retain the requested network mode.

For x64 offline experiments, permit an additional fresh disk initialized from the exact normalized Fast archive. Require a separate profile marker, an empty destination, a matching SHA256 pair and the WSL import operation that copies the VHDX. Verify the installed release and record the usual upgrade file list. The template is never an active disk. Use normal tar updates on an existing Fast disk. Keep ordered ext4 data, barriers, the journal and application flushes. Limit the virtual size to 128 GiB and leave host sparse allocation as imported.

On persistent profiles a clean stop can publish a bounded task cache manifest. Activation in another session requires a fresh native Docker image lookup and a full digest check. Consume the manifest before activating a root. Discard interrupted or invalid copies and never retain task scratch mounts or prepared capabilities. The cache is disposable even when the owner’s Docker data is persistent.

During the [first verification after reopening](../benchmarks/2026-12-15-recheck/README.md#checking-a-saved-image), allow one scoped worker to request read-ahead in reverse directory order. Limit hints to the first MiB of each nonempty regular file within the same 8,192-entry and 64 MiB tree limits. Keep the cache writer lock until the worker has joined. Execute the complete ordered SHA-256 verification independently of the worker's observations or availability. This keeps the optimization out of engine startup and leaves the checkpoint format unchanged.

Bridge removal can overlap crun's cleanup after the agent confirms both init exit and an empty cgroup through the pinned events file for that launch. Inconclusive observations fall back to waiting for crun. The runtime remains the authority for exit status. Never use loss of output as a signal to revoke the network. The completion contract stays the same for either order.

For common bridge and local volume commands, use the public Docker API and preserve explicit options. Resolve a bridge to its identity before removing it. An explicit shared namespace or an empty volume with copying disabled changes behavior, so neither is automatic. Use the bundled Compose plugin for selected shell commands after validating its path and the private configuration. Keep the official CLI route available.

## Network and runtime changes

The offline x64 Fast guest prepends a private directory to the verified
daemon's search path for nftables. Its helper accepts only the pinned
daemon's `nft -f -` operation in the agent's own network and mount
namespaces. A different caller, namespace or command delegates to
`/usr/sbin/nft` before consuming input. In particular, embedded DNS
rules are still installed by the ordinary tool inside the sandbox.

The helper uses the same Alpine libnftables parser and waits for the
batch result and output flush. A successful batch can leave one
close-only child holding the final netfilter socket reference during
kernel reclamation. An exclusive, nonblocking lock bounds this to one
holder. If the socket cannot be identified, the lock is busy, or
allocation fails, disposal stays synchronous. Submitted batches are
never replayed. The helper adds no listener, firewall policy or rule
cache. The [kernel batch handling](https://github.com/microsoft/WSL2-Linux-Kernel/blob/linux-msft-wsl-6.18.58.1/net/netfilter/nfnetlink.c)
and [netfilter cleanup path](https://github.com/microsoft/WSL2-Linux-Kernel/blob/linux-msft-wsl-6.18.58.1/net/netfilter/nf_tables_api.c)
distinguish the update result from subsequent object reclamation.

For a reaped init in a hook-free private container, the shim checks the
saved crun state and the reserved empty cgroup. Only the crun delete
child sees an empty, read-only view over the container cgroups. The shim
retains the original directory handle and verifies removal of the real
leaf and reservation before reporting completion. Forced deletion and
uncertain ownership never select this optimization. Docker still owns
the full container lifecycle, state, networks and exit reporting.

## Consequences

Disposable engine storage trades persistence and memory for fewer disk waits. Named volumes share its lifetime. Windows bind mounts and profile configuration survive engine shutdown. Report its results separately. The resident client can negotiate raw binary replies to avoid text conversions. It continues to support the original JSON protocol.

The resident client changes the invocation path. Its compact output, finite I/O and selective flag support are documented. The short-task API cannot implement service containers or interactive jobs. A prepared filesystem can require a second copy of an image. Pinning two roots and limiting import size bounds that cost. Network isolation means that published Docker ports do not become Windows services. The optional helper introduces a separate distribution and licensing obligation.

The prototype keeps the standard Docker API available for ordinary Docker jobs and the integrated BuildKit solver for builds. A faster one-off task or reusing an existing archive must be reported separately from the corresponding full lifecycle. Score only the preselected cases that exceeded 100 ms in the original comparison. Include p95, failure counts, cleanup, binary fidelity, memory, CPU and each setup's startup cost before proposing adoption.

The optional disk needs extra local storage for its template. A non-sparse copy can retain host allocation after guest deletions. The disk changes neither the existing profiles nor their limits. An image removed through Docker may still have a private task copy until eviction or `task prune`. A missing original image cannot authorize the next session to execute it.
