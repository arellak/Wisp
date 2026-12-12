# Optional single-node Kubernetes (GH-68)

**Recommendation — defer the toggle on the current WSL backend.** The immediate blocker is isolation. In WSL 2 NAT mode, Wisp's distro shares networking with other WSL distros. A cluster needs its own routes, service rules and port allocation. A second distro alone cannot provide that boundary. The [WSL coexistence findings](../config.md#sharing-the-wsl-network-with-docker-desktop) apply even to a cluster with no user pods.

## Runtime choice

| Candidate | What it buys | What Wisp would have to own |
| --- | --- | --- |
| K3s with `--docker` | The bundled cri-dockerd adapter lets pods use the existing Moby engine and its local images. | Keep Kubernetes workloads out of ordinary container cleanup. Coordinate Docker restarts and upgrades with the cluster. Verify sandbox containers, pod limits and restart behavior under Wisp's cgroup. |
| K3s with its bundled containerd | The upstream default keeps cluster workloads separate from the Docker UI and Docker prune operations. | Budget for a second runtime and image store. Track cluster activity separately because Docker container counts cannot decide when it is safe to stop. Provide an explicit path to import locally built images. |

Prefer the second option for an isolated prototype. Avoid pointing kubelet at Moby's private containerd socket. The [K3s runtime guide](https://docs.k3s.io/advanced#using-docker-as-the-container-runtime) describes the two supported integration paths. The actual memory difference between them still needs measurement.

## Cost and networking

[K3s requirements](https://docs.k3s.io/installation/requirements) list two cores and 2 GB of RAM for a server. The [upstream resource profile](https://docs.k3s.io/reference/resource-profiling) reports 1596 M for a single server with a workload and SQLite on its Intel test system. These are upstream sizing figures. They do not measure an idle Wisp cluster or predict a precise increase in Windows working set. [ADR-009](../adr/009-resource-budget.md) budgets 200 MB for the idle Linux engine. Keep the default path free of cluster downloads, services, timers, listeners and kubeconfig changes.

The [default networking services](https://docs.k3s.io/networking/networking-services) can occupy ports 80 and 443. Network policy rules can also survive disabling the controller. Disabling packaged ingress alone does not isolate routing or service rules. First demonstrate isolation in a dedicated VM or a fully separated guest network namespace. The latter must include the runtime, CNI and every cluster child. Keep all processes under Wisp's resource controls. Never change the shared VM's root cgroup, global sysctls or firewall to accommodate a cluster.

## Windows access and lifecycle

1. On explicit enable, fetch a version-pinned binary and verify its SHA256 before execution. Start the server under agent supervision. Keep an active cluster from being stopped by Docker's idle policy. Wait for readiness before advertising access.
2. Forward the guest API on TCP 6443 through a user-scoped host connection to a dedicated loopback port. Require a matching certificate subject alternative name and retain CA verification. Fail on port conflicts.
3. Treat [the generated kubeconfig](https://docs.k3s.io/cluster-access) as an administrator credential. Keep the key and certificate in a user-only Wisp file, outside logs and diagnostics. Refresh the copy after certificate renewal. Map only the Wisp cluster, user and context. Use `wisp` for the context and distinct names for the cluster and user.
4. Preview the merge into `%USERPROFILE%\.kube\config` and ask before writing. If `KUBECONFIG` selects other files, offer a separate file and show the explicit invocation. Honor [Kubernetes merge precedence](https://kubernetes.io/docs/concepts/configuration/organize-cluster-access-kubeconfig/#merging-kubeconfig-files). Reject collisions with unowned entries. Preserve the current context, unrelated keys, extensions and relative references. Back up, check for concurrent edits and replace atomically. Never flatten unrelated credentials into Wisp's file.
5. On disable, stop the cluster and forwarding, remove only unchanged Wisp-owned entries and retain persistent data until a separate confirmed deletion.

## Evidence needed before shipping

Use `cargo xtask k3s-readiness trials.json` to compare measurements offline.
The tool reads a file and performs no cluster, network or WSL operations.
Record the host, hardware, software versions and networking evidence alongside
the file. The two isolation flags record operator observations. The command
cannot independently verify isolation or authorize a rollout.

The JSON object has booleans `isolated_network` and `sibling_network_unchanged`
and an array `trials` with exactly three matched runs. Each run has `docker`
(metrics), `cri_dockerd` and `containerd`. Each of the latter two contains
`windows_node_ready` from Windows kubectl, `after_disable_memory_bytes` after
returning to Docker alone, and `metrics`. See the [synthetic test fixture](../../xtask/src/k3s.rs).

For each metrics object record the following integer values.

| Key | Measurement |
|---|---|
| `startup_ms` | Start to Docker ready and, if enabled, node ready |
| `idle_memory_bytes` | Median Wisp subtree memory during five idle minutes |
| `idle_cpu_usec_300s` | Change in subtree CPU usage over the same 300 seconds |
| `disk_bytes` | Allocated guest disk after startup |
| `workload_memory_bytes` | Median subtree memory with the same application running |

Use matching sample intervals, images and workloads, including the Docker-only
baseline. Each reported value is the median of the three within-run differences.
Retain raw results and host working-set samples to inspect variation.

### Test environment

Run on an isolated disposable guest. Compare Docker alone, each runtime with one ready node and no user pods, and each with the same small deployment. Record cold start, five-minute idle memory and CPU, disk use, and resources after disable. Sample the whole Wisp subtree and the VM working-set delta. Repeat three times and report medians with versions and hardware. Verify `kubectl --context wisp get nodes` from Windows, restart, port conflicts, a pre-existing context of the same name, certificate rotation and disabling with an edited kubeconfig. Check the host and sibling networking remain unchanged.

This is a source review and experiment plan. No cluster was started, no kubeconfig was read or written and no local memory figures are claimed.
