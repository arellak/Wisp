# macOS engine host study (GH-70)

[Proposed ADR-016](../adr/016-macos-backend.md) records the recommendation. This study and the prototype checks were prepared on Windows. The Mac boot, resource and event tests below have **not** run. No host memory or speed ranking is measured here.

## VM ownership

| Option | Integration cost | Runtime and maintenance trade-off |
| --- | --- | --- |
| [objc2-virtualization](https://docs.rs/objc2-virtualization/latest/objc2_virtualization/) | Bind Apple's lifecycle, delegate callbacks and queue affinity behind one small Rust module. | No separate VM manager process. Wisp owns the unsafe boundary, error handling and SDK compatibility tests. Prefer for the product. |
| [vfkit](https://github.com/crc-org/vfkit) | Start a VZ VM from a command line and supervise the child. | Useful for isolating image issues before writing bindings. Another executable to pin, license, sign, update and monitor. |
| [Lima with VZ](https://lima-vm.io/docs/config/vmtype/vz/) | Use an existing VM manager, guest agent and instance configuration. | Fastest way to compare behavior against an established implementation. Duplicates lifecycle, sharing, networking and forwarding that Wisp already owns or needs to share with HCS. |

Direct bindings minimize the number of Wisp-managed processes. Measure total host footprint including virtualization services and helpers before making a memory claim. [ADR-015](../adr/015-implementation-language.md) limits Go to the HCS helper. Use external tools for comparison without adding a Go runtime dependency to the Mac product.

## Boot and storage

Start with native arm64 guests on Apple Silicon. Build a matching x86_64 kernel and userspace for Intel. Reuse the [Alpine and Moby image recipe](../adr/010-distro-image.md) with architecture-specific pins. A WSL import tar lacks a bootable kernel. Supply a matching Linux kernel plus initramfs with virtio block, console, vsock, filesystem and network support. Include cgroup v2, overlayfs and the engine's netfilter requirements. Ship source and notices for the kernel and matching modules.

Use [direct Linux boot](https://docs.rs/objc2-virtualization/latest/objc2_virtualization/struct.VZLinuxBootLoader.html) with the kernel URL, initrd URL and kernel command line. The initramfs mounts a versioned system image and a separate writable ext4 data disk, then starts a minimal init that reaps children and supervises wisp-agent. Keep Docker and containerd state on the data disk. Shut down cleanly before replacing the system image. Preserve the previous image until readiness succeeds. EFI adds firmware state and a bootloader without a requirement for a user-installed OS. A disk image and direct kernel boot are compatible choices.

## Host API and files

Use one [VZ virtio socket device](https://developer.apple.com/documentation/virtualization/vzvirtiosocketdevice) for agent control and per-client data connections. The host already owns the VM instance, so discovery is unnecessary. Associate every stream with the current boot, keep the agent handshake and preserve both half-closes for exec and attach. Detect VM exit, fail pending calls and discard the old connection state before reconnecting. Expose a private Unix socket at `~/.wisp/run/docker.sock` with a mode 0700 parent and mode 0600 socket. Use its absolute expanded path in the `wisp` Docker context. Keep control IPC separate.

Start with Apple's [virtiofs directory shares](https://docs.rs/objc2-virtualization/latest/objc2_virtualization/struct.VZVirtioFileSystemDeviceConfiguration.html). Map a user-approved root such as `/Users/me/src` to a stable per-share tag. Mount the share at `/run/wisp/shares/<id>`. Translate only component-boundary descendants and preserve the relative suffix. Reject symlink escapes, unapproved siblings and unsupported file types. A read-only grant stays read-only even for a writable Docker request. Never export every home directory by default.

Measure a cold and warm dependency install, metadata walks and sequential I/O against the guest disk. Test host saves, atomic replacement, rename, delete, case-only rename and nested edits with guest inotify. [Lima's event bridge](https://lima-vm.io/docs/config/mount/#mount-inotify) is experimental and documents missed removals. Do not promise event delivery or touch user files to force notifications. Compare GH-74's shared file service if native behavior is insufficient.

## Memory and networking

Set the VM ceiling at creation and retain guest cgroup limits. Try guest page-cache reclaim first. Under pressure request a lower [traditional balloon target](https://developer.apple.com/documentation/virtualization/vzvirtiotraditionalmemoryballoondevice/targetvirtualmachinememorysize), in MiB increments with a workload reserve. The guest may decline. Restore capacity before admitting work. Treat automatic free-page reporting as a separate capability. Verify negotiated features and measure physical footprint before load, after freeing anonymous memory, after cache reclaim and after ballooning. Never infer returned bytes from a successful setter. Stop the VM at idle for complete release.

Use [VZ NAT](https://developer.apple.com/documentation/virtualization/vznatnetworkdeviceattachment) for outbound traffic during the spike. NAT alone does not provide Wisp's publication contract. Relay published ports through a host listener and guest forwarder over vsock. Reconcile actual ports after engine restart, including ephemeral ports, UDP, address families, conflicts and teardown. Give `host.docker.internal` a synthetic guest gateway to the host forwarder. Keep the host Docker API off TCP. Compare [gvisor-tap-vsock](https://github.com/containers/gvisor-tap-vsock) for dynamic forwarding and DNS semantics. Avoid a dependency on bridged vmnet for this single-user workflow.

## Disposable VZ prototype

[The Lima template](wisp-vz.yaml) boots a native Ubuntu guest with VZ, starts the static Moby daemon pinned for Wisp and forwards its Unix socket. It disables host directory mounts, SSH agent forwarding, proxy inheritance and automatic TCP/UDP forwarding. The guest uses Docker's managed containerd. This trial isolates the boot and host API questions. It uses Lima's guest agent and Ubuntu's kernel, so it leaves the Alpine boot image, Wisp agent, direct framework bindings and vsock transport unverified.

Use a short checkout path on a Mac with VZ support, a current [Lima](https://lima-vm.io/docs/config/vmtype/vz/) installation including its native guest agent, and a standalone Docker CLI. From the repository root run the following in Bash. The private [Lima home](https://lima-vm.io/docs/config/environment-variables/) keeps the guest and its root-equivalent Docker socket separate from existing instances. The temporary client config holds no registry credentials. The VM needs outbound HTTPS for the Moby archive. No Docker Desktop instance is required.

```bash
(
  set -eu
  test "$(uname -s)" = Darwin
  command -v limactl >/dev/null
  command -v docker >/dev/null
  umask 077
  mkdir -p .cache
  trial=$(mktemp -d "$PWD/.cache/vz.XXXXXX")
  export HOME="$trial" LIMA_HOME="$trial/lima" DOCKER_CONFIG="$trial/docker"
  unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_API_VERSION
  mkdir "$LIMA_HOME" "$DOCKER_CONFIG"
  cleanup() {
    if [ -d "$LIMA_HOME/wisp-vz" ]; then
      limactl delete --force wisp-vz || {
        echo "Cleanup failed. Retained the private trial at $trial" >&2
        exit 1
      }
    fi
    rm -rf -- "$trial"
  }
  trap cleanup EXIT
  trap 'exit 1' HUP INT TERM
  limactl start --tty=false --name=wisp-vz ./docs/research/wisp-vz.yaml
  socket="$LIMA_HOME/wisp-vz/sock/docker.sock"
  test -S "$socket"
  docker context create wisp-test --docker "host=unix://$socket"
  server=$(docker --context wisp-test version --format '{{.Server.Os}}/{{.Server.Arch}} {{.Server.Version}}')
  echo "$server"
  case "$(uname -m) $server" in
    "arm64 linux/arm64 29.10.2"|"x86_64 linux/amd64 29.10.2") ;;
    *) echo "Unexpected server" >&2; exit 1 ;;
  esac
  docker --context wisp-test ps
  test "$(docker context show)" = default
)
```

Record the macOS and Lima versions, host CPU, server line, successful container listing and cleanup result. On a fresh engine the listing should have only its header. A server mismatch or missing socket fails the run. The temporary home is deleted after the VM. If VM deletion fails, use the printed private path for recovery.

The two cloud images use [Ubuntu's SHA256 list](https://cloud-images.ubuntu.com/releases/noble/release-20261017/SHA256SUMS). When updating the bundle, keep the guest URL, digests and expected server version aligned with [x64](../../distro/versions.toml) and [ARM64](../../distro/arm64.toml). Use the [Lima socket forwarding reference](https://lima-vm.io/docs/config/port/) when changing the endpoint.

On Windows x64, the parsed guest template matched both repository Moby pins. The guest scripts and host example passed shell syntax checks. With stand-ins for Lima, Docker, the socket and cleanup, the host example accepted both native architecture responses and failed on a server mismatch, missing socket, failed start, failed listing and failed VM deletion. These checks cover control flow only. No virtualization or Docker API call was exercised.

## Mac acceptance run

1. On a clean Apple Silicon Mac, verify the [virtualization entitlement](https://developer.apple.com/documentation/virtualization/adding-the-virtualization-entitlement-to-your-project) on the VM-owning executable. Validate the VZ configuration and capture the guest serial console. Confirm that the agent becomes ready and that a failed boot leaves the previous disk usable.
2. Connect a private temporary Docker context to the test socket. Run `docker --context wisp-test ps` from macOS, then `run --rm hello-world`. Check the server OS and native architecture and verify that the default context stayed unchanged.
3. Exercise exec, cancellation, compose, a project under an approved root, the event matrix, loopback TCP and UDP and host access. Restart with a named volume and verify a marker. Confirm idle stop removes the VM footprint and the next request restarts it.
4. Repeat on Intel. Record hardware, macOS build, SDK, image hashes, errors, three cold and warm medians and the [resource budget](../adr/009-resource-budget.md) deltas.
5. Package the daemon as a per-user launch agent with a menu-bar item and an on-demand Slint GUI. Sign nested code and the app with Developer ID, use the hardened runtime, [notarize](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution) and staple the distribution. Test a downloaded DMG on a clean machine, updates and removal of only Wisp-owned launch items and contexts.
