//! Release targets. Keep the existing x64 paths and isolate ARM64 outputs,
//! including downloads whose upstream filenames are identical on both targets.
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Arch {
    X64,
    Arm64,
}

impl Arch {
    pub fn label(self) -> &'static str {
        match self {
            Self::X64 => "x64",
            Self::Arm64 => "arm64",
        }
    }

    pub fn windows(self) -> &'static str {
        match self {
            Self::X64 => "x86_64-pc-windows-msvc",
            Self::Arm64 => "aarch64-pc-windows-msvc",
        }
    }

    pub fn linux(self) -> &'static str {
        match self {
            Self::X64 => "x86_64-unknown-linux-musl",
            Self::Arm64 => "aarch64-unknown-linux-musl",
        }
    }

    pub fn dir(self, base: PathBuf) -> PathBuf {
        match self {
            Self::X64 => base,
            Self::Arm64 => base.join(self.label()),
        }
    }

    pub fn check_exe(self, path: &std::path::Path) -> anyhow::Result<()> {
        use anyhow::Context;
        let mut file =
            std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let machine = match self {
            Self::X64 => 0x8664,
            Self::Arm64 => 0xaa64,
        };
        check_image(&mut file, machine).with_context(|| {
            format!(
                "expected a {} executable at {}",
                self.label(),
                path.display(),
            )
        })
    }

    fn from_cpu(cpu: &str) -> anyhow::Result<Self> {
        match cpu {
            "x86_64" => Ok(Self::X64),
            "aarch64" => Ok(Self::Arm64),
            _ => anyhow::bail!("unsupported host architecture {cpu}"),
        }
    }

    pub fn host() -> anyhow::Result<Self> {
        Self::from_cpu(std::env::consts::ARCH)
    }

    pub fn native(self) -> bool {
        Self::host().ok() == Some(self)
    }

    pub fn require_native(self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.native(),
            "use a native {} host and Rust toolchain for WSL builds and MSI validation",
            self.label(),
        );
        Ok(())
    }
}

// Read only the headers, even for large CLI plugins. The input pins still cover file contents.
// Layout and field offsets: https://learn.microsoft.com/windows/win32/debug/pe-format
fn check_image(file: &mut std::fs::File, machine: u16) -> anyhow::Result<()> {
    use anyhow::ensure;
    use std::io::{Read, Seek, SeekFrom};

    const EXECUTABLE_IMAGE: u16 = 0x0002;
    const DLL: u16 = 0x2000;
    const MEM_EXECUTE: u32 = 0x2000_0000;
    const SECTION_LEN: u64 = 40;

    let len = file.metadata()?.len();
    let mut dos = [0; 64];
    file.read_exact(&mut dos)?;
    let pe = u64::from(u32::from_le_bytes(dos[60..64].try_into()?));
    ensure!(&dos[..2] == b"MZ" && pe >= 64, "invalid DOS header");
    file.seek(SeekFrom::Start(pe))?;
    let mut header = [0; 24];
    file.read_exact(&mut header)?;
    ensure!(&header[..4] == b"PE\0\0", "invalid PE signature");
    ensure!(header[4..6] == machine.to_le_bytes(), "wrong PE machine");
    let sections = u16::from_le_bytes(header[6..8].try_into()?);
    let optional = u16::from_le_bytes(header[20..22].try_into()?);
    let flags = u16::from_le_bytes(header[22..24].try_into()?);
    ensure!(
        flags & (EXECUTABLE_IMAGE | DLL) == EXECUTABLE_IMAGE,
        "expected a standalone executable image",
    );
    ensure!((1..=96).contains(&sections), "invalid section count");
    let mut magic = [0; 2];
    file.read_exact(&mut magic)?;
    ensure!(
        optional >= 112 && magic == 0x20bu16.to_le_bytes(),
        "expected PE32+",
    );

    let table = pe + 24 + u64::from(optional);
    let end = table + SECTION_LEN * u64::from(sections);
    ensure!(end <= len, "truncated PE section table");
    file.seek(SeekFrom::Start(table))?;
    let mut executable = false;
    for _ in 0..sections {
        let mut section = [0; SECTION_LEN as usize];
        file.read_exact(&mut section)?;
        let size = u32::from_le_bytes(section[16..20].try_into()?);
        if size == 0 {
            continue;
        }
        let start = u64::from(u32::from_le_bytes(section[20..24].try_into()?));
        ensure!(
            start >= end && start + u64::from(size) <= len,
            "invalid PE section extent",
        );
        let attributes = u32::from_le_bytes(section[36..40].try_into()?);
        executable |= attributes & MEM_EXECUTE != 0;
    }
    ensure!(executable, "no executable PE section with file data");
    Ok(())
}

#[cfg(test)]
pub(crate) fn arm64_image() -> Vec<u8> {
    let mut image = vec![0; 1024];
    image[..2].copy_from_slice(b"MZ");
    image[0x3c] = 64;
    image[64..70].copy_from_slice(b"PE\0\0\x64\xaa");
    image[70] = 1; // One section.
    image[84] = 240; // PE32+ optional header length.
    image[86] = 2; // Executable image.
    image[88..90].copy_from_slice(&0x20bu16.to_le_bytes());
    let section = &mut image[328..368];
    section[16..20].copy_from_slice(&512u32.to_le_bytes());
    section[20..24].copy_from_slice(&512u32.to_le_bytes());
    section[36..40].copy_from_slice(&0x6000_0020u32.to_le_bytes());
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;

    #[test]
    fn rejects_a_mixed_package_before_running_the_binaries() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("tool.exe");
        std::fs::write(&file, arm64_image()).unwrap();
        Arch::Arm64.check_exe(&file).unwrap();
        assert!(Arch::X64.check_exe(&file).is_err());
    }

    #[test]
    fn matching_machine_requires_complete_headers_and_executable_data() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("tool.exe");
        let image = arm64_image();
        for len in [70, 87, 90, 327, 367, 1023] {
            std::fs::write(&file, &image[..len]).unwrap();
            assert!(Arch::Arm64.check_exe(&file).is_err(), "length {len}");
        }
        for (index, value) in [
            (0, 0),     // No DOS signature.
            (87, 0x20), // DLL.
            (89, 1),    // PE32.
            (347, 255), // Raw data extends past EOF.
            (349, 0),   // Raw data overlaps headers.
            (367, 0),   // No executable section.
        ] {
            let mut bad = image.clone();
            bad[index] = value;
            std::fs::write(&file, bad).unwrap();
            assert!(Arch::Arm64.check_exe(&file).is_err(), "offset {index}");
        }
    }

    #[test]
    fn release_targets_and_downloads_are_distinct() {
        let path = PathBuf::from("dist");
        assert_eq!(Arch::X64.dir(path.clone()), path);
        assert_eq!(Arch::Arm64.dir(path.clone()), path.join("arm64"));
        assert!(Arch::from_cpu("unknown").is_err());
        for arch in [Arch::X64, Arch::Arm64] {
            assert_eq!(Arch::from_str(arch.label(), false).unwrap(), arch);
            let cpu = arch.windows().split('-').next().unwrap();
            assert_eq!(Arch::from_cpu(cpu).unwrap(), arch);
            assert!(arch.linux().starts_with(cpu));
        }
    }
}
