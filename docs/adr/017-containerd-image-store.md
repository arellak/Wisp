# ADR-017 — Opt-in containerd image store

- Status: Deferred (2026-12-13)
- Issue: [#230](https://github.com/arellak/Wisp/issues/230)

[ADR-010](010-distro-image.md) remains in force. The owner chose to keep the classic store and
not pursue this now: a stable core comes first, and the migration and rollback work below is large
and puts existing images and containers at risk. Revisit only with the evidence listed at the end.

## Context

The classic overlay2 store keeps the current migration and recovery path stable.
The [containerd image store](https://docs.docker.com/engine/storage/containerd/)
can keep a multi-platform image index and its attestations locally. Changing
stores hides the previous store's images and containers. Compressed content and
unpacked layers can coexist, increasing disk usage. The Docker data root alone
does not account for the containerd content directory.

## Proposed decision

1. Keep classic storage for all upgrades, imports and unattended setups. Offer
   containerd as an explicit choice on a fresh distro. A fresh distro has no
   previously initialized engine state. An empty image list is insufficient.
2. Record the choice in Wisp's per-distro state before first startup. Pass it
   through a versioned agent request. Require an agent that acknowledges the
   feature. Fail before starting dockerd on an unknown value or mismatched
   agent. Keep both settings under Wisp's control. For classic, render
   `storage-driver=overlay2` and `features.containerd-snapshotter=false`.
   For containerd, omit the graph driver and enable the snapshotter. Reject
   conflicting custom driver overrides before writing the candidate file.
3. Use the existing supervised containerd. Validate the candidate with the
   pinned dockerd and check the running engine's `DriverStatus` for
   `driver-type=io.containerd.snapshotter.v1` before declaring it ready.
   Surface the active store and any mismatch in diagnostics. Do not retry
   against another store after a failed start.
4. Keep switching an initialized distro out of the ordinary settings editor.
   Offer a separate migration flow only after the recovery tests below pass.

## Migration and rollback

Inventory both stores and record the source engine ID, image references and
digests, stopped containers, mounts, networks and volumes. Refuse an active
migration, build or container. Require a verified offline backup of the whole
distro on separate storage. Export irreplaceable images and preserve manifests
and attestations in an OCI archive or trusted registry. Recreate containers
from their definitions. Export writable-layer data separately.

Check free space on the host and in the guest for the backup, both stores,
temporary archives and unpacked content. If the estimate is incomplete, stop
and explain which measurement failed. Never prune the previous store.

Keep a durable record of the previous choice and migration phase. Only commit
after a restart and comparison of the inventory. On interruption, offer resume
or restore. Stop the engine, restore the previous choice and validate the old
inventory before returning to service. If shared volume or network state
changed, restore the verified distro backup into a separate recovery distro and
verify it before replacing anything. Switching image stores cannot roll back
changes to volume contents. Block a downgrade to a release unaware of the
selected store until recovery completes.

## Evidence required before enabling the choice

Use disposable Wisp engines and isolated networks. Check the following cases.

- Upgrade a classic engine containing a tagged image, stopped container and
  populated volume. Verify the default and all data survive.
- Build and load a two-platform image with provenance and an SBOM. Inspect
  both platform manifests and attestation descriptors locally after restart.
- Interrupt each migration phase, simulate low disk and an incompatible agent,
  and recover the original image digests, containers and volume checksums.
- Verify diagnostics and disk accounting for both stores, including containerd
  content, and test uninstall, export, backup restoration and downgrade refusal.

Until then, use a registry or an OCI archive to keep multi-platform output.
The active engine configuration is unchanged by this proposal.
