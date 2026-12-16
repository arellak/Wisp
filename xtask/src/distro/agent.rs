use std::{
    path::PathBuf,
    process::{Command, Stdio},
};

use anyhow::{Context, bail, ensure};

use crate::{
    arch::Arch,
    util::{cargo, run_status, workspace_root},
};

const STANDARD: &str = "release-agent";
const FAST: &str = "release-agent-fast";

const ELF_HEADER_LEN: usize = 64;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EM_X86_64: u16 = 0x3e;
const EM_AARCH64: u16 = 0xb7;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const PHDR_LEN: usize = 56;
const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PF_X: u32 = 1;

pub fn check_static(arch: Arch, elf: &[u8]) -> anyhow::Result<()> {
    check_elf(arch, elf, None)
}

const MUSL_INTERPRETER: &[u8] = b"/lib/ld-musl-x86_64.so.1\0";

pub(crate) fn check_fast_nft(elf: &[u8]) -> anyhow::Result<()> {
    check_elf(Arch::X64, elf, Some(MUSL_INTERPRETER))
}

fn check_elf(arch: Arch, elf: &[u8], interpreter: Option<&[u8]>) -> anyhow::Result<()> {
    ensure!(
        elf.len() >= ELF_HEADER_LEN && elf.starts_with(b"\x7fELF"),
        "not an ELF binary",
    );
    ensure!(elf[4] == ELFCLASS64, "not a 64-bit ELF binary");
    ensure!(elf[5] == ELFDATA2LSB, "not a little-endian ELF binary");
    let machine = u16::from_le_bytes(field(elf, 18)?);
    ensure!(
        machine
            == match arch {
                Arch::X64 => EM_X86_64,
                Arch::Arm64 => EM_AARCH64,
            },
        "built for ELF machine {machine:#x}, expected {}",
        arch.linux(),
    );
    let kind = u16::from_le_bytes(field(elf, 16)?);
    ensure!(
        matches!(kind, ET_EXEC | ET_DYN),
        "not an executable ELF image",
    );
    let table = usize::try_from(u64::from_le_bytes(field(elf, 32)?))?;
    let entry_len = usize::from(u16::from_le_bytes(field(elf, 54)?));
    let entries = usize::from(u16::from_le_bytes(field(elf, 56)?));
    ensure!(
        table >= ELF_HEADER_LEN && entry_len == PHDR_LEN && entries > 0,
        "missing or invalid ELF64 program header table",
    );
    let headers = elf
        .get(table..)
        .and_then(|bytes| bytes.get(..entries * PHDR_LEN))
        .context("truncated ELF64 program header table")?;
    let mut executable = false;
    let mut dynamic = false;
    for header in headers.as_chunks::<PHDR_LEN>().0 {
        let segment = u32::from_le_bytes(field(header, 0)?);
        if segment == PT_INTERP {
            let expected = interpreter.context(
                "dynamically linked (has an ELF interpreter); expected a static musl binary",
            )?;
            let start = usize::try_from(u64::from_le_bytes(field(header, 8)?))?;
            let size = usize::try_from(u64::from_le_bytes(field(header, 32)?))?;
            ensure!(
                !dynamic
                    && size == expected.len()
                    && elf.get(start..).is_some_and(|s| s.starts_with(expected)),
                "unexpected or repeated ELF interpreter",
            );
            dynamic = true;
        }
        if segment == PT_LOAD {
            let flags = u32::from_le_bytes(field(header, 4)?);
            let start = usize::try_from(u64::from_le_bytes(field(header, 8)?))?;
            let size = usize::try_from(u64::from_le_bytes(field(header, 32)?))?;
            ensure!(
                start.checked_add(size).is_some_and(|end| end <= elf.len()),
                "truncated ELF load segment",
            );
            executable |= flags & PF_X != 0 && size != 0;
        }
    }
    ensure!(executable, "no executable ELF load segment");
    ensure!(dynamic == interpreter.is_some(), "missing musl interpreter");
    Ok(())
}

fn field<const N: usize>(elf: &[u8], offset: usize) -> anyhow::Result<[u8; N]> {
    offset
        .checked_add(N)
        .and_then(|end| elf.get(offset..end))
        .and_then(|bytes| bytes.try_into().ok())
        .context("the ELF file is truncated")
}

fn configure_zig(build: &mut Command) -> anyhow::Result<()> {
    let zigbuild = cargo()
        .args(["zigbuild", "--help"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !zigbuild {
        bail!(
            "cargo-zigbuild is not installed: cargo install --locked cargo-zigbuild (or pass --agent <path>)",
        );
    }

    if let Some(zig) = zig_from_python() {
        build.env("CARGO_ZIGBUILD_ZIG_PATH", zig);
    }
    Ok(())
}

fn use_rust_lld(arch: Arch, fast: bool) -> bool {
    fast && arch == Arch::X64
}

fn build_command(arch: Arch, fast: bool) -> Command {
    let mut build = cargo();
    if use_rust_lld(arch, fast) {
        // GH-310: Zig's per-thread allocation pools retained memory across
        // short-lived task workers. Use the pinned target's static musl.
        build.arg("build");
        build.env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld");
    } else {
        build.arg("zigbuild");
    }
    build.args([
        "--package",
        "wisp-agent",
        "--bins",
        "--target",
        arch.linux(),
        "--profile",
        if fast { FAST } else { STANDARD },
    ]);
    if fast {
        build.args(["--jobs", "2"]);
    }
    build
}

/// Keep the ADR-008 cross-build for standard profiles and ARM64.
pub fn cross_build(arch: Arch, fast: bool) -> anyhow::Result<PathBuf> {
    let profile = if fast { FAST } else { STANDARD };
    let target = arch.linux();
    let mut build = build_command(arch, fast);
    if !use_rust_lld(arch, fast) {
        configure_zig(&mut build)?;
    }
    if !run_status(build)? {
        bail!("cross-building wisp-agent for {target} failed");
    }

    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("target"));
    let binary = target_dir.join(target).join(profile).join("wisp-agent");
    if !binary.is_file() {
        bail!("the agent build did not produce {}", binary.display());
    }
    check_static(arch, &std::fs::read(&binary)?)?;
    Ok(binary)
}

/// cargo-zigbuild only probes `python3 -m ziglang`, which on Windows often is a different
/// Python than the one `pip install ziglang` used, so point it at the binary directly.
fn zig_from_python() -> Option<String> {
    if std::env::var_os("CARGO_ZIGBUILD_ZIG_PATH").is_some() || zig_on_path() {
        return None;
    }
    const FIND_ZIG: &str = "import os, ziglang; \
        print(os.path.join(os.path.dirname(ziglang.__file__), 'zig.exe' if os.name == 'nt' else 'zig'))";
    ["python", "python3", "py"].into_iter().find_map(|python| {
        let out = Command::new(python)
            .args(["-c", FIND_ZIG])
            .current_dir(workspace_root())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let path = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        (out.status.success() && std::path::Path::new(&path).is_file()).then_some(path)
    })
}

fn zig_on_path() -> bool {
    Command::new("zig")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const PHDR_OFFSET: usize = ELF_HEADER_LEN;

    #[test]
    fn only_x64_fast_cross_builds_select_the_bundled_linker() {
        use std::ffi::OsStr;

        for (arch, fast, command, linker) in [
            (Arch::X64, true, "build", Some("rust-lld")),
            (Arch::X64, false, "zigbuild", None),
            (Arch::Arm64, true, "zigbuild", None),
            (Arch::Arm64, false, "zigbuild", None),
        ] {
            let build = build_command(arch, fast);
            let args = build.get_args().collect::<Vec<_>>();
            assert_eq!(args[0], command);
            assert!(args.windows(2).any(|p| p == ["--target", arch.linux()]));
            assert_eq!(args.windows(2).any(|p| p == ["--jobs", "2"]), fast);
            let selected = build.get_envs().find_map(|(name, value)| {
                (name == "CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER")
                    .then_some(value)
                    .flatten()
            });
            assert_eq!(selected, linker.map(OsStr::new));
        }
    }

    pub(crate) fn agent_fixture(arch: Arch) -> Vec<u8> {
        let machine = match arch {
            Arch::X64 => EM_X86_64,
            Arch::Arm64 => EM_AARCH64,
        };
        elf(ELFCLASS64, machine, &[PT_LOAD])
    }

    pub(crate) fn fast_nft_fixture() -> Vec<u8> {
        let mut bytes = elf(ELFCLASS64, EM_X86_64, &[PT_INTERP, PT_LOAD]);
        let offset = bytes.len() as u64;
        bytes.extend_from_slice(MUSL_INTERPRETER);
        let at = PHDR_OFFSET;
        bytes[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
        bytes[at + 32..at + 40].copy_from_slice(&(MUSL_INTERPRETER.len() as u64).to_le_bytes());
        bytes
    }

    #[test]
    fn only_the_fast_firewall_helper_accepts_the_guest_musl_interpreter() {
        let mut helper = fast_nft_fixture();
        check_fast_nft(&helper).unwrap();
        assert!(check_static(Arch::X64, &helper).is_err());
        assert!(check_fast_nft(&agent_fixture(Arch::X64)).is_err());
        let last = helper.len() - 1;
        helper[last] = b'x';
        assert!(check_fast_nft(&helper).is_err());
        helper.truncate(last);
        assert!(check_fast_nft(&helper).is_err());
    }

    fn elf(class: u8, machine: u16, program_headers: &[u32]) -> Vec<u8> {
        let mut bytes = vec![0; PHDR_OFFSET + PHDR_LEN * program_headers.len()];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = class;
        bytes[5] = ELFDATA2LSB;
        bytes[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        bytes[32..40].copy_from_slice(&(PHDR_OFFSET as u64).to_le_bytes());
        bytes[54..56].copy_from_slice(&(PHDR_LEN as u16).to_le_bytes());
        bytes[56..58].copy_from_slice(&(program_headers.len() as u16).to_le_bytes());
        for (index, p_type) in program_headers.iter().enumerate() {
            let at = PHDR_OFFSET + index * PHDR_LEN;
            bytes[at..at + 4].copy_from_slice(&p_type.to_le_bytes());
            if *p_type == PT_LOAD {
                bytes[at + 4..at + 8].copy_from_slice(&PF_X.to_le_bytes());
                bytes[at + 32..at + 40].copy_from_slice(&1u64.to_le_bytes());
            }
        }
        bytes
    }

    #[test]
    fn accepts_static_x86_64() {
        check_static(Arch::X64, &elf(ELFCLASS64, EM_X86_64, &[6, 1, 1, 2])).unwrap();
    }

    #[test]
    fn arm64_rejects_an_x64_agent_and_dynamic_linking() {
        check_static(Arch::Arm64, &elf(ELFCLASS64, 0xb7, &[1])).unwrap();
        assert!(check_static(Arch::Arm64, &elf(ELFCLASS64, EM_X86_64, &[1])).is_err());
        assert!(check_static(Arch::Arm64, &elf(ELFCLASS64, 0xb7, &[PT_INTERP])).is_err());
    }

    #[test]
    fn rejects_other_machines_and_classes() {
        let aarch64 = check_static(Arch::X64, &elf(ELFCLASS64, 0xb7, &[1])).unwrap_err();
        assert!(aarch64.to_string().contains("0xb7"), "{aarch64}");
        assert!(check_static(Arch::X64, &elf(1, EM_X86_64, &[1])).is_err());
        assert!(check_static(Arch::X64, b"MZ\x90\x00").is_err());
    }

    #[test]
    fn rejects_dynamic_binaries() {
        let err =
            check_static(Arch::X64, &elf(ELFCLASS64, EM_X86_64, &[6, PT_INTERP, 1])).unwrap_err();
        assert!(err.to_string().contains("static"), "{err}");
    }

    #[test]
    #[ignore = "requires cargo-zigbuild, Zig and the aarch64-unknown-linux-musl target"]
    fn arm64_agent_binary() {
        let path = cross_build(Arch::Arm64, false).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(check_static(Arch::X64, &bytes).is_err());
        println!(
            "ARM64 wisp-agent, {} bytes, SHA256 {}",
            bytes.len(),
            crate::download::sha256_file(&path).unwrap(),
        );
    }

    #[test]
    fn arm64_requires_complete_headers_and_a_loadable_segment() {
        let check = |bytes: &[u8]| assert!(check_static(Arch::Arm64, bytes).is_err());
        check(&elf(ELFCLASS64, EM_AARCH64, &[]));
        check(&elf(ELFCLASS64, EM_AARCH64, &[6]));
        let mut bytes = elf(ELFCLASS64, EM_AARCH64, &[1]);
        check(&bytes[..PHDR_OFFSET + 4]);
        bytes[54..56].copy_from_slice(&0u16.to_le_bytes());
        check(&bytes);
    }

    #[test]
    fn executable_data_must_be_present_in_the_file() {
        let mut bytes = elf(ELFCLASS64, EM_AARCH64, &[PT_LOAD]);
        bytes[16..18].copy_from_slice(&ET_DYN.to_le_bytes());
        check_static(Arch::Arm64, &bytes).unwrap();
        bytes[PHDR_OFFSET + 4] = 0;
        assert!(check_static(Arch::Arm64, &bytes).is_err());
        bytes[PHDR_OFFSET + 4] = 1;
        bytes[PHDR_OFFSET + 8..PHDR_OFFSET + 16].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(check_static(Arch::Arm64, &bytes).is_err());
    }

    #[test]
    fn rejects_truncated_program_headers() {
        let mut bytes = elf(ELFCLASS64, EM_X86_64, &[1, 1]);
        bytes.truncate(PHDR_OFFSET + PHDR_LEN);
        assert!(check_static(Arch::X64, &bytes).is_err());
    }
}
