# What Wisp's Linux agent can take on

15 December 2026 · [GH-310](https://github.com/arellak/Wisp/issues/310) · [Fast profile](../fast.md) · [Storage measurements](../benchmarks/2026-12-15-persistent/README.md) · [Task networking measurements](../benchmarks/2026-12-15-peer/README.md)

Wisp already ships a Linux agent. It is the program inside WSL that starts and watches the engine, receives requests from Windows and runs Fast tasks. Wisp starts it automatically. There is nothing extra to install.

## Who launches a command?

| Request | Work inside Wisp's WSL distro | What the user gets |
|---|---|---|
| `docker run --rm` or the resident `Invoke-WispFast run --rm` | Moby manages the container. In the measured Fast profile, containerd launches the Wisp shim and the shim calls crun. | A real Docker container with its requested network, mounts, logs and exit status. The resident client waits for removal. |
| `Invoke-WispFast task run --prepared` | The agent takes a verified local image and a fresh isolated workspace and launches crun directly. It verifies cleanup before reporting completion. | A bounded offline command. No Docker container ID, bridge, published ports or Docker log stream. |
| `Invoke-WispFast task run --prepared --peer PORT` | The same agent gives the job a single-use namespace and relays TCP connections to the selected port on the private engine's loopback. | A short job with access to one service. The optional `--bridge` uses a private bridge and virtual Ethernet. |

See the [agent entry point](../../crates/wisp-agent/src/main.rs), [Docker start and wait path](../../crates/wisp-cli/src/fast/docker/process.rs), [task dispatcher](../../crates/wisp-agent/src/linux/fast/mod.rs) and [task runner](../../crates/wisp-agent/src/linux/fast/run.rs). The [earlier runtime experiment](https://github.com/arellak/Wisp/issues/306) replaced a component below containerd. Moby still owned the operations above it.

## What Kiri documents

- **Windows.** Kiri serves a Windows named pipe and shares one persistent WSL connection between Docker clients. Inside WSL the bridge forwards them to its Linux engine. See [Kiri on Windows](https://docs.runkiri.com/kiri-runtime/windows/). Wisp already has a persistent control channel and a [measured Hyper-V socket transport](../adr/011-transport.md). A transport change alone has little supporting evidence here.
- **Container creation.** Kiri implements the Docker API itself. Its [Linux documentation](https://docs.runkiri.com/kiri-runtime/linux/) describes an agent launching the child directly into new namespaces and a cgroup, bypassing dockerd, containerd, the per-container shim and the separate OCI runtime program. Its [launch walkthrough](https://runkiri.com/blog/posts/how-kiri-starts-a-container/) describes reusing unpacked image layers, adding a private writable overlay and configuring the bridge through kernel interfaces. The walkthrough follows the Mac implementation. Its VM timings do not establish Windows costs.
- **Completion.** Kiri [describes its Mac measurement](https://runkiri.com/blog/numbers/) as reporting the exit after removing the container record, with file deletion following. The [earlier Wisp investigation](kiri.md) also identified deferred link deletion and reduced metadata writes for auto-removed containers at a specific revision. Neither source quantifies those savings for the Windows run. A quick reply and a completely reclaimed system need separate measurements.
- **Builds.** [Kiri Forge](https://docs.runkiri.com/kiri-runtime/forge/) describes a persistent worker and reusing steps by their inputs. Wisp's persistent BuildKit already reuses layers. In the saved tests, the input archive took about 1–2 ms to prepare. Measure the solve and export separately before changing the uploader.

This investigation used public documentation, benchmark data and Wisp's existing notes. I neither installed Kiri nor inspected its source. All new experiments ran on Wisp.

## Which numbers are comparable?

Kiri [reports 78 ms](https://runkiri.com/benchmarks/) for `docker run --rm alpine true` and 57 ms for `docker exec … true`. These are medians of 20 PowerShell calls using Docker CLI 29.9.2, cached images and Kiri 0.0.1 in Ubuntu 24.04 on one Windows 11 PC. The [3.1 ms result](https://runkiri.com/bench/results.json) used a Mac, the Docker API directly and `--network none`. The 78 ms result also predates the current bundled Windows distro. There is no same-machine comparison here.

Wisp's [persistent profile data](../benchmarks/2026-12-15-persistent/summary.csv) come from our Windows 11 setup with Docker CLI 29.10.2 and WSL 3.0.5.0. These are medians in milliseconds.

| Warm operation | Windows Docker CLI | Resident Wisp client |
|---|---:|---:|
| Run and remove `alpine true` on the default bridge | 538.93 | 401.77 |
| Same operation with `--network none` | 334.60 | 206.61 |
| Execute `true` inside an existing container | 145.45 | 20.71 |

Even `docker --version` took 114.33 ms here. That startup control illustrates the cost of a new CLI process. No startup cost was subtracted from the table. For small commands the resident client avoids launching a new Windows process every time. The bridge-free Docker lifecycle still takes twice the 100 ms target.

I paired measured rounds by profile and round number, excluding warmups. In the [20 existing resident pairs](../benchmarks/2026-12-15-persistent/samples.csv), adding the bridge to `alpine true` cost a median **197.23 ms**. In the [separate lifecycle controls](../benchmarks/2026-12-15-persistent/controls.csv) the corresponding stage differences were **68.54 ms to start** and **123.45 ms to stop**. These are medians of within-round differences. The controls start and stop a sleeping process and run the bridge section later, so their times cannot be added to reconstruct `run --rm` or assigned to a specific kernel call.

## What we built and measured

The [one-peer task](../fast.md#one-private-tcp-peer) keeps crun as the OCI runtime. A prepared offline echo previously took 33.71 ms at the median and 38.48 ms at p95. That left a rough budget of 66 ms for added work on the median. A real HTTP request checks that a task can use the network. The Docker control creates a visible container with different guarantees.

1. The default peer uses one namespace and a local address. The bridge variant uses a second namespace, a bridge and a virtual Ethernet pair. Only a client socket to the relay has a route to the selected service. Both modes keep outbound routing disabled.
2. The agent can hold one unused endpoint per mode and never reuses a job's network. The `--fresh-network` control creates everything on demand. A group deletion removes the links belonging to one bridge in its own namespace. A second check confirms removal.
3. The [measurements](../benchmarks/2026-12-15-peer/README.md) separate first output, crun exit, network removal and replenishment. The agent may start bridge removal once it confirms the init process is gone and the original cgroup is empty. The caller still waits for the entire cleanup. The interruption and upgrade checks use persistent volumes.
4. `docker run` and Compose stay on upstream Moby. Meeting the same target for a fully Docker-visible container would require a separate engine-level design under [ADR-002](../adr/002-engine-runtime.md) and [ADR-018](../adr/018-fast-profile.md).

The [latest measurements](../benchmarks/2026-12-15-recheck/README.md) include a second change inside the agent. On the first use of a saved image after a clean stop, one worker asks Linux to read upcoming files while the verifier hashes the tree. The verifier still checks each byte. The experiment separates engine startup, image verification and the first task to show where the time went.
