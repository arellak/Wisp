use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

use super::versions::Versions;
use crate::{download::sha256_file, util::workspace_root};

/// Where the inputs land inside the build distro. distro/setup.sh deletes it again.
pub const STAGE_DIR: &str = "/tmp/wisp-build";

pub struct Inputs {
    pub minirootfs: PathBuf,
    pub moby_bundle: PathBuf,
    pub agent: PathBuf,
    pub runtime: PathBuf,
}

pub struct BuildInfo {
    pub commit: String,
    pub date: String,
    /// The commit time in Unix seconds: the mtime of every entry in the tarball.
    pub timestamp: u64,
}

/// Writes everything distro/setup.sh needs as one tar stream. The stream and setup.sh do not
/// depend on WSL: any matching Alpine root that unpacks the stream to STAGE_DIR and runs
/// `sh STAGE_DIR/setup.sh` produces the same rootfs.
pub fn write_inputs(
    writer: impl Write,
    versions: &Versions,
    inputs: &Inputs,
    info: &BuildInfo,
) -> anyhow::Result<()> {
    let distro_dir = workspace_root().join("distro");
    let checksums = format!(
        "{}  moby.tgz\n{}  wisp-agent\n{}  {}\n",
        versions.moby.bundle.sha256,
        sha256_file(&inputs.agent)?,
        sha256_file(&inputs.runtime)?,
        super::RUNTIME_BIN,
    );

    let mut tar = tar::Builder::new(writer);
    tar.mode(tar::HeaderMode::Deterministic);
    append_bytes(&mut tar, "build.env", build_env(versions, info).as_bytes())?;
    append_bytes(&mut tar, "inputs.sha256", checksums.as_bytes())?;
    tar.append_path_with_name(distro_dir.join("setup.sh"), "setup.sh")?;
    tar.append_path_with_name(&inputs.moby_bundle, "moby.tgz")?;
    tar.append_path_with_name(&inputs.agent, "wisp-agent")?;
    tar.append_path_with_name(&inputs.runtime, super::RUNTIME_BIN)?;
    tar.append_dir_all("rootfs", distro_dir.join("rootfs"))?;
    tar.into_inner()?.flush()?;
    Ok(())
}

fn append_bytes<W: Write>(
    tar: &mut tar::Builder<W>,
    name: &str,
    data: &[u8],
) -> anyhow::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_entry_type(tar::EntryType::Regular);
    tar.append_data(&mut header, name, data)?;
    Ok(())
}

fn build_env(versions: &Versions, info: &BuildInfo) -> String {
    let vars = [
        ("DISTRO_VERSION", versions.distro.version.clone()),
        ("ALPINE_VERSION", versions.alpine.version.clone()),
        ("MOBY_VERSION", versions.moby.version.clone()),
        ("BUILD_COMMIT", info.commit.clone()),
        ("BUILD_DATE", info.date.clone()),
        ("APK_REPOSITORIES", versions.alpine.repositories.join(" ")),
        ("APK_PACKAGES", versions.apk.requests().join(" ")),
        ("APK_EXPECTED", versions.apk.expected().join(" ")),
        ("MOBY_BINARIES", versions.moby.binaries.join(" ")),
    ];
    render_env(&vars)
}

fn render_env(vars: &[(&str, String)]) -> String {
    vars.iter()
        .map(|(key, value)| format!("{key}={}\n", shell_quote(value)))
        .collect()
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Uses the commit date, not the wall clock, so /etc/wisp-release is reproducible.
pub fn build_info() -> BuildInfo {
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(workspace_root())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())?;
        String::from_utf8(out.stdout)
            .ok()
            .map(|text| text.trim().to_owned())
    };
    let dirty = git(&["status", "--porcelain"]).is_some_and(|out| !out.is_empty());
    let commit = git(&["rev-parse", "--short=12", "HEAD"])
        .filter(|commit| !commit.is_empty())
        .map(|commit| {
            if dirty {
                format!("{commit}-dirty")
            } else {
                commit
            }
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let date = git(&["log", "-1", "--format=%cI"])
        .filter(|date| !date.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    let timestamp = git(&["log", "-1", "--format=%ct"])
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or(0);
    BuildInfo {
        commit,
        date,
        timestamp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_shell_values() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn renders_env_lines() {
        let vars = [("A", "1 2".to_owned()), ("B", String::new())];
        assert_eq!(render_env(&vars), "A='1 2'\nB=''\n");
    }

    #[test]
    fn stages_every_input() {
        let versions =
            Versions::load(&workspace_root().join("distro").join("versions.toml")).unwrap();
        let script = workspace_root().join("distro").join("setup.sh");
        let inputs = Inputs {
            minirootfs: script.clone(),
            moby_bundle: script.clone(),
            agent: script.clone(),
            runtime: script,
        };
        let info = BuildInfo {
            commit: "abc".to_owned(),
            date: "2026-01-01T00:00:00Z".to_owned(),
            timestamp: 1_767_225_600,
        };
        let mut buf = Vec::new();
        write_inputs(&mut buf, &versions, &inputs, &info).unwrap();
        let mut archive = tar::Archive::new(&buf[..]);
        let names: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        for expected in [
            "build.env",
            "inputs.sha256",
            "setup.sh",
            "moby.tgz",
            "wisp-agent",
            super::super::RUNTIME_BIN,
            "rootfs/etc/wsl.conf",
            "rootfs/etc/docker/daemon.json",
            "rootfs/etc/wisp-release",
        ] {
            assert!(names.iter().any(|n| n == expected), "{expected} missing");
        }
    }
}
