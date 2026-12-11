use std::{ffi::OsStr, path::Path, process::Stdio, time::Duration};

use tokio::process::Command;

use super::{
    DistroName, WslAction, WslError,
    detect::{VersionReport, classify_version_failure, parse_version_output},
    output::{decode_output, error_code, parse_distro_list},
};

const QUICK: Duration = Duration::from_secs(60);
const SLOW: Duration = Duration::from_secs(15 * 60);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(crate) const ROOT: &str = "root";

pub(crate) fn command() -> Command {
    let mut cmd = Command::new("wsl.exe");
    cmd.env("WSL_UTF8", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

pub(crate) fn exec_command<S: AsRef<OsStr>>(
    distro: &DistroName,
    program: &str,
    args: &[S],
) -> Command {
    let mut cmd = command();
    cmd.args(["--distribution"])
        .arg(distro)
        .args(["--user", ROOT, "--exec", program])
        .args(args);
    cmd
}

struct Captured {
    success: bool,
    status: String,
    stdout: String,
    text: String,
}

async fn capture(
    action: WslAction,
    mut cmd: Command,
    limit: Duration,
) -> Result<Captured, WslError> {
    let child = cmd.spawn().map_err(|e| WslError::spawn(action, e))?;
    let output = tokio::time::timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| WslError::Timeout {
            action,
            after: limit,
        })?
        .map_err(|e| WslError::spawn(action, e))?;
    let stdout = decode_output(&output.stdout);
    let stderr = decode_output(&output.stderr);
    let text = format!("{}\n{}", stdout.trim(), stderr.trim())
        .trim()
        .to_owned();
    Ok(Captured {
        success: output.status.success(),
        status: output.status.to_string(),
        stdout,
        text,
    })
}

async fn run(
    action: WslAction,
    distro: Option<&DistroName>,
    cmd: Command,
    limit: Duration,
) -> Result<String, WslError> {
    let captured = capture(action, cmd, limit).await?;
    if captured.success {
        Ok(captured.stdout)
    } else {
        Err(WslError::from_output(
            action,
            distro,
            captured.status,
            &captured.text,
        ))
    }
}

pub async fn version() -> Result<VersionReport, WslError> {
    let mut cmd = command();
    cmd.arg("--version");
    let captured = capture(WslAction::Version, cmd, QUICK).await?;
    match parse_version_output(&captured.stdout) {
        Some(report) if captured.success => Ok(report),
        _ => Err(classify_version_failure(&captured.text)),
    }
}

/// All registered distros. Read-only, so it may see distros Wisp does not manage.
pub async fn list() -> Result<Vec<String>, WslError> {
    let mut cmd = command();
    cmd.args(["--list", "--quiet"]);
    let captured = capture(WslAction::List, cmd, QUICK).await?;
    if captured.success {
        return Ok(parse_distro_list(&captured.stdout));
    }
    if error_code(&captured.text)
        .is_some_and(|code| code.contains("WSL_E_DEFAULT_DISTRO_NOT_FOUND"))
    {
        return Ok(Vec::new());
    }
    Err(WslError::from_output(
        WslAction::List,
        None,
        captured.status,
        &captured.text,
    ))
}

pub async fn is_registered(distro: &DistroName) -> Result<bool, WslError> {
    Ok(list().await?.iter().any(|name| name == distro.as_str()))
}

pub async fn import(
    distro: &DistroName,
    install_dir: &Path,
    tarball: &Path,
) -> Result<(), WslError> {
    let mut cmd = command();
    cmd.arg("--import")
        .arg(distro)
        .arg(install_dir)
        .arg(tarball)
        .args(["--version", "2"]);
    run(WslAction::Import, Some(distro), cmd, SLOW)
        .await
        .map(drop)
}

pub async fn set_sparse(distro: &DistroName) -> Result<(), WslError> {
    let mut cmd = command();
    cmd.arg("--manage")
        .arg(distro)
        .args(["--set-sparse", "true"]);
    run(WslAction::SetSparse, Some(distro), cmd, QUICK)
        .await
        .map(drop)
}

pub async fn terminate(distro: &DistroName) -> Result<(), WslError> {
    let mut cmd = command();
    cmd.arg("--terminate").arg(distro);
    run(WslAction::Terminate, Some(distro), cmd, QUICK)
        .await
        .map(drop)
}

/// Deletes the distro and its disk. Only for disposable `wisp-test-*` distros; uninstalling
/// Wisp itself is the installer's job.
pub async fn unregister_test_distro(distro: &DistroName) -> Result<(), WslError> {
    if !distro.is_test() {
        return Err(WslError::Protected(distro.clone()));
    }
    let mut cmd = command();
    cmd.arg("--unregister").arg(distro);
    run(WslAction::Unregister, Some(distro), cmd, QUICK)
        .await
        .map(drop)
}

pub async fn exec<S: AsRef<OsStr>>(
    distro: &DistroName,
    program: &str,
    args: &[S],
) -> Result<String, WslError> {
    let cmd = exec_command(distro, program, args);
    run(WslAction::Exec, Some(distro), cmd, QUICK).await
}

pub async fn exec_with_stdin<S: AsRef<OsStr>>(
    distro: &DistroName,
    program: &str,
    args: &[S],
    stdin: std::fs::File,
) -> Result<String, WslError> {
    let mut cmd = exec_command(distro, program, args);
    cmd.stdin(Stdio::from(stdin));
    run(WslAction::Exec, Some(distro), cmd, SLOW).await
}
