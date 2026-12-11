use std::{
    path::PathBuf,
    process::{Command, Stdio},
};

use anyhow::{Context, bail, ensure};

use crate::util::{cargo, run_status, workspace_root};

const TARGET: &str = "x86_64-unknown-linux-musl";
const PROFILE: &str = "release-agent";

const ELF_HEADER_LEN: usize = 64;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EM_X86_64: u16 = 0x3e;
const PT_INTERP: u32 = 3;

pub fn check_static_x86_64(elf: &[u8]) -> anyhow::Result<()> {
    ensure!(
        elf.len() >= ELF_HEADER_LEN && elf.starts_with(b"\x7fELF"),
        "not an ELF binary",
    );
    ensure!(elf[4] == ELFCLASS64, "not a 64-bit ELF binary");
    ensure!(elf[5] == ELFDATA2LSB, "not a little-endian ELF binary");
    let machine = u16::from_le_bytes(field(elf, 18)?);
    ensure!(
        machine == EM_X86_64,
        "built for ELF machine {machine:#x}, not x86_64",
    );
    let table = usize::try_from(u64::from_le_bytes(field(elf, 32)?))?;
    let entry_len = usize::from(u16::from_le_bytes(field(elf, 54)?));
    let entries = usize::from(u16::from_le_bytes(field(elf, 56)?));
    for index in 0..entries {
        let offset = index
            .checked_mul(entry_len)
            .and_then(|o| o.checked_add(table))
            .context("program header table is out of range")?;
        ensure!(
            u32::from_le_bytes(field(elf, offset)?) != PT_INTERP,
            "dynamically linked (has an ELF interpreter); wisp-agent must be a static musl binary",
        );
    }
    Ok(())
}

fn field<const N: usize>(elf: &[u8], offset: usize) -> anyhow::Result<[u8; N]> {
    offset
        .checked_add(N)
        .and_then(|end| elf.get(offset..end))
        .and_then(|bytes| bytes.try_into().ok())
        .context("the ELF file is truncated")
}

/// Cross-builds wisp-agent with cargo-zigbuild (ADR-008), with Zig as the linker.
pub fn cross_build() -> anyhow::Result<PathBuf> {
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

    let mut build = cargo();
    build.args([
        "zigbuild",
        "--package",
        "wisp-agent",
        "--target",
        TARGET,
        "--profile",
        PROFILE,
    ]);
    if let Some(zig) = zig_from_python() {
        build.env("CARGO_ZIGBUILD_ZIG_PATH", zig);
    }
    if !run_status(build)? {
        bail!("cross-building wisp-agent for {TARGET} failed");
    }

    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("target"));
    let binary = target_dir.join(TARGET).join(PROFILE).join("wisp-agent");
    if !binary.is_file() {
        bail!("cargo zigbuild did not produce {}", binary.display());
    }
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
mod tests {
    use super::*;

    const PHDR_OFFSET: usize = ELF_HEADER_LEN;
    const PHDR_LEN: usize = 56;

    fn elf(class: u8, machine: u16, program_headers: &[u32]) -> Vec<u8> {
        let mut bytes = vec![0; PHDR_OFFSET + PHDR_LEN * program_headers.len()];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = class;
        bytes[5] = ELFDATA2LSB;
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        bytes[32..40].copy_from_slice(&(PHDR_OFFSET as u64).to_le_bytes());
        bytes[54..56].copy_from_slice(&(PHDR_LEN as u16).to_le_bytes());
        bytes[56..58].copy_from_slice(&(program_headers.len() as u16).to_le_bytes());
        for (index, p_type) in program_headers.iter().enumerate() {
            let at = PHDR_OFFSET + index * PHDR_LEN;
            bytes[at..at + 4].copy_from_slice(&p_type.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn accepts_static_x86_64() {
        check_static_x86_64(&elf(ELFCLASS64, EM_X86_64, &[6, 1, 1, 2])).unwrap();
    }

    #[test]
    fn rejects_other_machines_and_classes() {
        let aarch64 = check_static_x86_64(&elf(ELFCLASS64, 0xb7, &[1])).unwrap_err();
        assert!(aarch64.to_string().contains("0xb7"), "{aarch64}");
        assert!(check_static_x86_64(&elf(1, EM_X86_64, &[1])).is_err());
        assert!(check_static_x86_64(b"MZ\x90\x00").is_err());
    }

    #[test]
    fn rejects_dynamic_binaries() {
        let err = check_static_x86_64(&elf(ELFCLASS64, EM_X86_64, &[6, PT_INTERP, 1])).unwrap_err();
        assert!(err.to_string().contains("static"), "{err}");
    }

    #[test]
    fn rejects_truncated_program_headers() {
        let mut bytes = elf(ELFCLASS64, EM_X86_64, &[1, 1]);
        bytes.truncate(PHDR_OFFSET + PHDR_LEN);
        assert!(check_static_x86_64(&bytes).is_err());
    }
}
