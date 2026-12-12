//! Run the real relay fixture once, with a second cleanup owner outside the test process.
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, ensure};

use crate::{
    arch::Arch,
    distro,
    util::{cargo, run_status, workspace_root},
    wsl,
};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

const SCENARIOS: [(&str, &str, &str); 2] = [
    (
        "wisp-platform",
        "install_start_docker_stop_upgrade_start",
        "accept",
    ),
    (
        "wispd",
        "docker_cli_through_the_relay_on_both_transports",
        "relay",
    ),
];

fn command(
    package: &str,
    test: &str,
    suffix: &str,
    temp: &Path,
    tarball: &Path,
    dist: &Path,
) -> Command {
    let mut cmd = cargo();
    cmd.args([
        "test",
        "-p",
        package,
        test,
        "--",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("WISP_INTEGRATION_SUFFIX", suffix)
    .env("WISP_TEST_DISTRO_TARBALL", tarball)
    .env("WISP_TEST_DIST", dist)
    .env("TMP", temp)
    .env("TEMP", temp)
    .env("WISP_HOME", temp.join("home"))
    .env_remove("WISP_TEST_OFFLINE_ROOTFS")
    .env_remove("WISP_TEST_LOGIN")
    .env_remove("WISP_TEST_RESET");
    cmd
}

fn cleanup(name: &str, temp: &Path) -> anyhow::Result<()> {
    if wsl::list_distros()?.iter().any(|d| d == name) {
        wsl::unregister(name)?;
        ensure!(
            !wsl::list_distros()?.iter().any(|d| d == name),
            "{name} still registered",
        );
    }
    std::fs::remove_dir_all(temp)?;
    Ok(())
}

fn check_bundle(arch: Arch, dist: &Path) -> anyhow::Result<()> {
    for file in [
        "bin/docker.exe",
        "cli-plugins/docker-buildx.exe",
        "cli-plugins/docker-compose.exe",
    ] {
        arch.check_exe(&dist.join(file)).with_context(|| {
            format!(
                "invalid or missing {file} (cargo xtask fetch-cli --arch {})",
                arch.label(),
            )
        })?;
    }
    Ok(())
}

pub fn run() -> anyhow::Result<bool> {
    ensure!(cfg!(windows), "integration requires Windows and WSL 2");
    let arch = Arch::host()?;
    let dist = arch.dir(workspace_root().join("dist"));
    let tarball = match std::env::var_os("WISP_TEST_DISTRO_TARBALL") {
        Some(file) => std::path::absolute(PathBuf::from(file))?,
        None => distro::default_tarball(arch)?,
    };
    ensure!(
        tarball.is_file(),
        "missing {} (cargo xtask build-distro)",
        tarball.display(),
    );
    check_bundle(arch, &dist)?;

    let suffix = format!("{}{}", wsl::random_suffix(), wsl::random_suffix());
    ctrlc::set_handler(|| {
        INTERRUPTED.store(true, Ordering::SeqCst);
        eprintln!("interrupted, waiting for the integration test to exit before cleanup");
    })
    .context("cannot install the Ctrl+C handler")?;
    for (package, test, purpose) in SCENARIOS {
        ensure!(
            !INTERRUPTED.load(Ordering::SeqCst),
            "integration interrupted",
        );
        let name = format!("wisp-test-{purpose}-{suffix}");
        ensure!(
            !wsl::list_distros()?
                .iter()
                .any(|d| d.eq_ignore_ascii_case(&name)),
            "{name} already exists",
        );
        let temp = std::env::temp_dir().join(&name);
        std::fs::create_dir(&temp)?;
        let result = run_status(command(package, test, &suffix, &temp, &tarball, &dist));
        let completed = temp.join("wisp-integration-done").is_file();
        if let Err(error) = cleanup(&name, &temp) {
            eprintln!(
                "WARNING: check for leftover distro {name} and directory {}",
                temp.display(),
            );
            return Err(error);
        }
        ensure!(
            !INTERRUPTED.load(Ordering::SeqCst),
            "integration interrupted",
        );
        ensure!(result? && completed, "{test} failed or did not run");
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_the_cli_and_both_plugins_before_wsl_setup() {
        let home = tempfile::tempdir().unwrap();
        let dist = home.path();
        std::fs::create_dir(dist.join("bin")).unwrap();
        std::fs::create_dir(dist.join("cli-plugins")).unwrap();
        let arm = crate::arch::arm64_image();
        let mut x64 = arm.clone();
        x64[68..70].copy_from_slice(&0x8664u16.to_le_bytes());
        let files = [
            "bin/docker.exe",
            "cli-plugins/docker-buildx.exe",
            "cli-plugins/docker-compose.exe",
        ];
        for file in files {
            std::fs::write(dist.join(file), &arm).unwrap();
        }
        check_bundle(Arch::Arm64, dist).unwrap();
        for file in files {
            std::fs::write(dist.join(file), &x64).unwrap();
            let error = check_bundle(Arch::Arm64, dist).unwrap_err().to_string();
            assert!(error.contains(file));
            assert!(error.contains("fetch-cli --arch arm64"));
            std::fs::write(dist.join(file), &arm).unwrap();
        }
    }

    #[test]
    fn each_case_gets_its_own_scratch_directory_and_no_shortcuts() {
        for (package, test, purpose) in SCENARIOS {
            let temp = Path::new(purpose);
            let cmd = command(
                package,
                test,
                "0123456789abcdef",
                temp,
                Path::new("bundle"),
                Path::new("dist"),
            );
            let env: std::collections::HashMap<_, _> = cmd
                .get_envs()
                .map(|(k, v)| (k.to_string_lossy(), v.map(PathBuf::from)))
                .collect();
            assert_eq!(env["TMP"], Some(temp.to_path_buf()));
            assert_eq!(env["WISP_HOME"], Some(temp.join("home")));
            assert_eq!(env["TEMP"], Some(temp.to_path_buf()));
            assert_eq!(env["WISP_TEST_RESET"], None);
            assert_eq!(env["WISP_TEST_LOGIN"], None);
            assert!(cmd.get_args().any(|arg| arg == test));
        }
    }
}
