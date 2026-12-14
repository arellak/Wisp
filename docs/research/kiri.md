# Kiri and short-lived Docker commands

[GH-305](https://github.com/arellak/Wisp/issues/305) covers the parts of the request path Wisp controls.

Kiri's [Windows results](https://runkiri.com/benchmarks/) report medians of 78 ms for
`docker run --rm alpine true` and 57 ms for an exec of `true`. They used Docker CLI
29.9.2 from PowerShell with cached images on one PC. These are end-to-end times.
The source below shows mechanisms in Kiri at revision `2620f7c`. It cannot tell
us how much each mechanism contributed to those Windows results.

## What Kiri controls

- The [Linux runtime](https://github.com/libracoder/kiri/blob/2620f7c4fd7a96ee449d07fcf5cf28fb417ad38c/crates/kiri-init/src/linux/container.rs#L1-L9)
  creates the container process directly in namespaces and a cgroup where the
  kernel permits it. For [exec](https://github.com/libracoder/kiri/blob/2620f7c4fd7a96ee449d07fcf5cf28fb417ad38c/crates/kiri-init/src/linux/container.rs#L1922-L2028)
  a helper joins the running container's environment and starts its child.
- Kiri [batches network changes](https://github.com/libracoder/kiri/blob/2620f7c4fd7a96ee449d07fcf5cf28fb417ad38c/crates/kiri-init/src/linux/net.rs#L1620-L1705)
  and retires old virtual links for deletion at the next attachment.
- For auto-removed containers the daemon [skips persisting the container record](https://github.com/libracoder/kiri/blob/2620f7c4fd7a96ee449d07fcf5cf28fb417ad38c/crates/kiri/src/daemon/engine.rs#L6409-L6413).
  It [keeps logs in memory](https://github.com/libracoder/kiri/blob/2620f7c4fd7a96ee449d07fcf5cf28fb417ad38c/crates/kiri/src/daemon/engine.rs#L6879-L6884)
  when the client is attached. The agent [reports exit before teardown](https://github.com/libracoder/kiri/blob/2620f7c4fd7a96ee449d07fcf5cf28fb417ad38c/crates/kiri-init/src/linux/agent.rs#L1556-L1560).

## What Wisp can batch

[ADR-002](../adr/002-engine-runtime.md) puts Moby in charge of the process,
network, logs and exit status. Wisp preserves those semantics and the
[per-client transport](../adr/011-transport.md). Its relay parses a request once
and sends headers and small complete bodies together. It only uses bytes
already available to it, so an upload or interactive session can proceed
without waiting for a full body.

The daemon reuses a private connection for a sequence of read-only requests.
Event streams remain separate. The tray and UDP followers drain bursts during
their existing 250 ms delay, then each fetches a fresh list. A bind mount
that needs pinning before start still gets an immediate check.

The pinned [Moby bridge code](https://github.com/moby/moby/blob/docker-v29.10.2/daemon/libnetwork/osl/interface_linux.go#L565-L609)
checks for a forwarding port at 10 ms intervals for up to 200 ms. The offline
WSL test uses a private network namespace. Its log shows Moby taking its
20 ms fallback when the port state file is invisible. That observation
only applies to the isolated fixture. It gives no evidence that normal Wisp
starts spend 200 ms waiting for a bridge.

The [relay tests](../../crates/wisp-engine/src/relay/tests.rs) count writes to
a ready sink. The [daemon tests](../../crates/wispd/src/containers.rs) count
connections and exercise recovery. These checks quantify work removed.
End-to-end latency still depends on the CLI, host and Moby.
