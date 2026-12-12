# Windows ARM64 release trial (GH-67)

The x64 paths and the default toolchain stay unchanged. Choose `--arch arm64` explicitly. Packaging and building the root filesystem need a matching native Windows host. The ARM64 install has not been tested on hardware yet.

Use an ARM64 Windows machine with WSL 2, the ARM64 MSVC build tools, a native Rust 1.100 toolchain and the [distro build prerequisites](../distro/README.md). Add the targets to that toolchain and run the following in a clean checkout.

```powershell
rustup target add aarch64-pc-windows-msvc aarch64-unknown-linux-musl
cargo xtask fetch-cli --arch arm64
cargo xtask build-distro --arch arm64
cargo xtask agent-acceptance --arch arm64 --isolated-network
cargo xtask package --arch arm64 -j 2 --allow-placeholder-key
```

This last command is for a development trial while the [committed update key](../release/update-key.pub) is a placeholder. That MSI cannot verify updates. For a release, build both native packages with the same [real public key](install.md#release-signing-key) and omit `--allow-placeholder-key`. Never publish a placeholder build.

`dist` is an alias for `package`. Outputs are in `dist/arm64` and the download cache is in `.cache/arm64`. A non-native host can run `fetch-cli --arch arm64` for SHA256 and [PE](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format) checks without running the binaries. The check requires a matching 64-bit executable, a complete section table, in-file data for each initialized section and at least one executable section with data. This is a packaging check. It cannot establish that Windows will load the image. The agent must be a static AArch64 ELF. Package staging checks the architecture of each executable and checks the APK database before generating notices. WiX selects its [native custom actions](https://docs.firegiant.com/wix/tools/wixext/quietexec/) from the package architecture.

Update [CLI pins](../cli/arm64.toml) and [distro pins](../distro/arm64.toml) together with the corresponding versions.toml. Docker and Alpine publish SHA256 files alongside their archives. For Compose, Buildx and wincred use the SHA256 digest of the Windows ARM64 asset on each GitHub release. The package versions and license metadata remain shared.

## Native integration checks

With the ARM64 bundle and distro in place on an isolated Windows ARM64 test host, run [the integration suite](../tests/integration/README.md). `cargo xtask check --integration -j 1` selects `aarch64-unknown-linux-musl` for the agent lint step on a native ARM64 toolchain. Before importing a distro it checks that Docker, Buildx and Compose in `dist/arm64` are ARM64 executables. Use a native toolchain for the trial. A process built for x64 selects the x64 artifacts even under emulation.

## Checks from an x64 host

With the matching Windows ARM64 Rust standard library available, run `cargo check --locked --target aarch64-pc-windows-msvc -j 1 -p wisp-cli -p wispd --bins`. This checks the CLI and daemon without linking an ARM64 executable or starting WSL. The GUI, MSI and native boot still require separate verification.

Run `cargo test -p xtask arm64_archive_machines -- --ignored --nocapture` to check the pinned Linux archives. The test verifies their SHA256 digests, then reads the ELF headers in the archives without extracting or running the programs.

On 2026-12-12 the x64 Windows trial passed both the CLI fetch and the archive test. The four Windows PE files were ARM64 (Docker CLI 29.10.2, Compose 5.8.1, Buildx 0.39.1 and wincred 0.9.14). Alpine 3.25.0 BusyBox and all eight selected Moby 29.10.2 binaries were little-endian AArch64 ELF64. The archive test does not run these binaries.

With Zig, cargo-zigbuild and the matching `aarch64-unknown-linux-musl` Rust target available, run `cargo test -p xtask arm64_agent_binary -- --ignored --nocapture`. This uses the distro builder's release-agent profile without importing a distro. It checks the AArch64 ELF header, a complete program header table, executable file data and absence of an ELF interpreter. It also checks that the x64 packaging path rejects this binary.

A Windows x64 cross-build of `c5e9617` with Rust 1.100.1 passed on 2026-12-12. The agent was 1,386,168 bytes with SHA256 `17ef542630df98f9abc1f1568d21603c5f6a1e8552f5a7e0b515fee1c328a0bc`. This digest identifies that trial only. Record a fresh digest for each release candidate. No ARM64 agent was executed and no MSI was installed.

## Hardware acceptance still required

1. Record Windows and WSL versions and the MSI checksum. Check that the isolated agent run, ICE validation, decompile checks and administrative extraction pass.
2. On a disposable ARM64 Windows profile install the ARM64 MSI. Confirm that the executables and the WSL distro are native and the existing Docker context choice is preserved.
3. Run `docker --context wisp version`, `docker --context wisp run --rm hello-world`, `docker compose version` and `docker buildx version`. Record client and server architectures and the hello-world output in GH-67.
4. Verify upgrade and uninstall in that disposable profile. Record results for startup, PATH, plugins and data retention.
