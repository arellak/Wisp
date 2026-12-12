# Windows ARM64 release trial (GH-67)

The x64 paths and the default toolchain stay unchanged. Choose `--arch arm64` explicitly. Packaging and building the root filesystem need a matching native Windows host. The ARM64 install has not been tested on hardware yet.

Use an ARM64 Windows machine with WSL 2, the ARM64 MSVC build tools, a native Rust 1.100 toolchain and the [distro build prerequisites](../distro/README.md). Add the targets to that toolchain and run the following in a clean checkout.

```powershell
rustup target add aarch64-pc-windows-msvc aarch64-unknown-linux-musl
cargo xtask fetch-cli --arch arm64
cargo xtask build-distro --arch arm64
cargo xtask agent-acceptance --arch arm64 --isolated-network
cargo xtask package --arch arm64 -j 2
```

`dist` is an alias for `package`. Outputs are in `dist/arm64` and the download cache is in `.cache/arm64`. A non-native host can run `fetch-cli --arch arm64` for SHA256 and [PE machine](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format#machine-types) checks without running the binaries. The agent must be a static AArch64 ELF. Package staging checks the architecture of each executable and checks the APK database before generating notices. WiX selects its [native custom actions](https://docs.firegiant.com/wix/tools/wixext/quietexec/) from the package architecture.

Update [CLI pins](../cli/arm64.toml) and [distro pins](../distro/arm64.toml) together with the corresponding versions.toml. Docker and Alpine publish SHA256 files alongside their archives. For Compose, Buildx and wincred use the SHA256 digest of the Windows ARM64 asset on each GitHub release. The package versions and license metadata remain shared.

## Checks from an x64 host

Run `cargo test -p xtask arm64_archive_machines -- --ignored --nocapture` to check the pinned Linux archives. The test verifies their SHA256 digests, then reads the ELF headers in the archives without extracting or running the programs.

On 2026-12-12 the x64 Windows trial passed both the CLI fetch and the archive test. The four Windows PE files were ARM64 (Docker CLI 29.10.2, Compose 5.8.1, Buildx 0.39.1 and wincred 0.9.14). Alpine 3.25.0 BusyBox and all eight selected Moby 29.10.2 binaries were little-endian AArch64 ELF64. The trial did not build the agent, install an MSI or boot an ARM64 distro.

## Hardware acceptance still required

1. Record Windows and WSL versions and the MSI checksum. Check that the isolated agent run, ICE validation, decompile checks and administrative extraction pass.
2. On a disposable ARM64 Windows profile install the ARM64 MSI. Confirm that the executables and the WSL distro are native and the existing Docker context choice is preserved.
3. Run `docker --context wisp version`, `docker --context wisp run --rm hello-world`, `docker compose version` and `docker buildx version`. Record client and server architectures and the hello-world output in GH-67.
4. Verify upgrade and uninstall in that disposable profile. Record results for startup, PATH, plugins and data retention.
