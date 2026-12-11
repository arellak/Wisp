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
        use std::{
            fs::File,
            io::{Read, Seek, SeekFrom},
        };
        let mut file =
            File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let mut offset = [0u8; 4];
        file.seek(SeekFrom::Start(0x3c))?;
        file.read_exact(&mut offset)?;
        file.seek(SeekFrom::Start(u32::from_le_bytes(offset).into()))?;
        let mut pe = [0u8; 6];
        file.read_exact(&mut pe)?;
        let machine = match self {
            Self::X64 => 0x8664,
            Self::Arm64 => 0xaa64,
        };
        anyhow::ensure!(
            &pe[..4] == b"PE\0\0" && u16::from_le_bytes([pe[4], pe[5]]) == machine,
            "{} is not a {} executable",
            path.display(),
            self.label(),
        );
        Ok(())
    }

    pub fn native(self) -> bool {
        matches!(
            (self, std::env::consts::ARCH),
            (Self::X64, "x86_64") | (Self::Arm64, "aarch64"),
        )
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;

    #[test]
    fn rejects_a_mixed_package_before_running_the_binaries() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("tool.exe");
        let mut image = vec![0; 64];
        image[0x3c] = 64;
        image.extend_from_slice(b"PE\0\0\x64\xaa");
        std::fs::write(&file, image).unwrap();
        Arch::Arm64.check_exe(&file).unwrap();
        assert!(Arch::X64.check_exe(&file).is_err());
    }

    #[test]
    fn release_targets_and_downloads_are_distinct() {
        let path = PathBuf::from("dist");
        assert_eq!(Arch::X64.dir(path.clone()), path);
        assert_eq!(Arch::Arm64.dir(path.clone()), path.join("arm64"));
        for arch in [Arch::X64, Arch::Arm64] {
            assert_eq!(Arch::from_str(arch.label(), false).unwrap(), arch);
            let cpu = arch.windows().split('-').next().unwrap();
            assert!(arch.linux().starts_with(cpu));
        }
    }
}
