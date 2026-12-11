use std::{
    hash::{BuildHasher, Hasher, RandomState},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, bail};
use wisp_platform::wsl::{decode_output, parse_distro_list};

const DISPOSABLE_PREFIXES: [&str; 2] = ["wisp-build-", "wisp-test-"];

pub fn is_disposable(name: &str) -> bool {
    DISPOSABLE_PREFIXES
        .iter()
        .any(|prefix| name.len() > prefix.len() && name.starts_with(prefix))
}

fn ensure_disposable(name: &str) -> anyhow::Result<()> {
    if !is_disposable(name) {
        bail!(
            "refusing to touch WSL distro {name:?}: xtask only manages wisp-build-* and wisp-test-*",
        );
    }
    Ok(())
}

pub fn random_suffix() -> String {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    format!("{:08x}", hasher.finish() as u32)
}

pub fn command() -> Command {
    let mut cmd = Command::new("wsl.exe");
    cmd.env("WSL_UTF8", "1");
    cmd
}

fn run_captured(mut cmd: Command, what: &str) -> anyhow::Result<Output> {
    let out = cmd
        .output()
        .with_context(|| format!("failed to start wsl.exe for {what}"))?;
    if !out.status.success() {
        let stdout = decode_output(&out.stdout);
        let stderr = decode_output(&out.stderr);
        bail!(
            "wsl.exe {what} failed ({}): {} {}",
            out.status,
            stdout.trim(),
            stderr.trim(),
        );
    }
    Ok(out)
}

pub fn list_distros() -> anyhow::Result<Vec<String>> {
    let mut cmd = command();
    cmd.args(["--list", "--quiet"]);
    let out = run_captured(cmd, "--list")?;
    Ok(parse_distro_list(&decode_output(&out.stdout)))
}

pub fn import(name: &str, install_dir: &Path, tarball: &Path) -> anyhow::Result<()> {
    ensure_disposable(name)?;
    let mut cmd = command();
    cmd.args(["--import", name])
        .arg(install_dir)
        .arg(tarball)
        .args(["--version", "2"]);
    run_captured(cmd, "--import").map(drop)
}

#[derive(Debug, Clone, Copy)]
pub enum ExportFormat {
    TarGz,
}

impl ExportFormat {
    fn as_arg(self) -> &'static str {
        match self {
            Self::TarGz => "tar.gz",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum User {
    Root,
}

impl User {
    fn as_arg(self) -> &'static str {
        match self {
            Self::Root => "root",
        }
    }
}

pub fn export(name: &str, file: &Path, format: ExportFormat) -> anyhow::Result<()> {
    ensure_disposable(name)?;
    let mut cmd = command();
    cmd.args(["--export", name])
        .arg(file)
        .args(["--format", format.as_arg()]);
    run_captured(cmd, "--export").map(drop)
}

pub fn terminate(name: &str) -> anyhow::Result<()> {
    ensure_disposable(name)?;
    let mut cmd = command();
    cmd.args(["--terminate", name]);
    run_captured(cmd, "--terminate").map(drop)
}

pub fn unregister(name: &str) -> anyhow::Result<()> {
    ensure_disposable(name)?;
    let mut cmd = command();
    cmd.args(["--unregister", name]);
    run_captured(cmd, "--unregister").map(drop)
}

/// Runs `program` directly (no login shell) so arguments keep their spaces.
pub fn exec<S: AsRef<str>>(
    name: &str,
    user: User,
    program: &str,
    args: &[S],
) -> anyhow::Result<Command> {
    ensure_disposable(name)?;
    let mut cmd = command();
    cmd.args([
        "--distribution",
        name,
        "--user",
        user.as_arg(),
        "--exec",
        program,
    ]);
    cmd.args(args.iter().map(AsRef::as_ref));
    Ok(cmd)
}

pub struct TempDistro {
    name: String,
    install_dir: PathBuf,
}

impl TempDistro {
    pub fn import(name: &str, install_dir: &Path, tarball: &Path) -> anyhow::Result<Self> {
        ensure_disposable(name)?;
        std::fs::create_dir_all(install_dir)
            .with_context(|| format!("cannot create {}", install_dir.display()))?;
        let distro = Self {
            name: name.to_owned(),
            install_dir: install_dir.to_path_buf(),
        };
        import(name, install_dir, tarball)?;
        Ok(distro)
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for TempDistro {
    fn drop(&mut self) {
        let registered = list_distros()
            .map(|names| names.contains(&self.name))
            .unwrap_or(true);
        if registered {
            match unregister(&self.name) {
                Ok(()) => println!("==> unregistered {}", self.name),
                Err(err) => eprintln!(
                    "error: could not unregister {}: {err:#}\n       run `wsl --unregister {}` by hand",
                    self.name, self.name,
                ),
            }
        }
        if self.install_dir.exists()
            && let Err(err) = std::fs::remove_dir_all(&self.install_dir)
        {
            eprintln!(
                "warning: could not delete {}: {err}",
                self.install_dir.display(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_build_and_test_distros_are_disposable() {
        assert!(is_disposable("wisp-build-1a2b3c4d"));
        assert!(is_disposable("wisp-test-distro"));
        assert!(!is_disposable("wisp"));
        assert!(!is_disposable("wisp-build-"));
        assert!(!is_disposable("docker-desktop"));
        assert!(!is_disposable("Ubuntu"));
    }

    #[test]
    fn refuses_foreign_distros() {
        assert!(unregister("docker-desktop").is_err());
        assert!(exec("wisp", User::Root, "/bin/true", &[] as &[&str]).is_err());
    }

    #[test]
    fn random_suffixes_differ() {
        assert_ne!(random_suffix(), random_suffix());
    }
}
