use std::{
    path::Path,
    process::{ChildStdin, Stdio},
};

use anyhow::{Context, bail};

use super::{
    check_interrupted, normalize,
    stage::{self, Inputs, STAGE_DIR},
    step,
    versions::Versions,
};
use crate::{
    util::run_status,
    wsl::{self, ExportFormat, TempDistro, User},
};

/// Runs the backend-neutral recipe (stage::write_inputs + distro/setup.sh) in a throwaway
/// WSL distro and exports the result, normalized. Dropping the returned guest unregisters it.
pub fn build(
    name: &str,
    work: &Path,
    versions: &Versions,
    inputs: &Inputs,
    export_to: &Path,
) -> anyhow::Result<TempDistro> {
    step(&format!("import {name}"));
    let distro = TempDistro::import(name, &work.join("disk"), &inputs.minirootfs)?;
    check_interrupted()?;

    step(&format!("upload inputs to {name}:{STAGE_DIR}"));
    let info = stage::build_info();
    let unpack = format!("rm -rf {STAGE_DIR} && mkdir -p {STAGE_DIR} && tar -xf - -C {STAGE_DIR}");
    upload(distro.name(), &unpack, |stdin| {
        stage::write_inputs(stdin, versions, inputs, &info)
    })?;
    check_interrupted()?;

    step(&format!("run distro/setup.sh in {name}"));
    let setup = wsl::exec(
        distro.name(),
        User::Root,
        "/bin/sh",
        &[format!("{STAGE_DIR}/setup.sh")],
    )?;
    if !run_status(setup)? {
        bail!("distro/setup.sh failed inside {name}");
    }
    check_interrupted()?;

    step(&format!("export {name}"));
    wsl::terminate(distro.name())?;
    let raw = work.join("export.tar");
    wsl::export(distro.name(), &raw, ExportFormat::Tar)?;
    check_interrupted()?;

    step("normalize: drop WSL-injected paths, sort entries, fix timestamps");
    let report = normalize::normalize(&raw, export_to, info.timestamp)?;
    std::fs::remove_file(&raw).ok();
    println!(
        "    {} entries; dropped {}",
        report.entries,
        if report.dropped.is_empty() {
            "nothing".to_owned()
        } else {
            report.dropped.join(", ")
        },
    );
    check_interrupted()?;
    Ok(distro)
}

/// Streams the inputs over stdin instead of reading them through /mnt/<drive>, which
/// depends on WSL drive automounting and drive-letter paths.
pub(super) fn upload(
    distro: &str,
    unpack: &str,
    write: impl FnOnce(ChildStdin) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut cmd = wsl::exec(distro, User::Root, "/bin/sh", &["-c", unpack])?;
    let mut child = cmd
        .stdin(Stdio::piped())
        .spawn()
        .context("failed to start wsl.exe")?;
    let stdin = child.stdin.take().context("wsl.exe stdin is not piped")?;
    let written = write(stdin);
    let status = child.wait().context("wsl.exe did not exit")?;
    if !status.success() {
        bail!("unpacking the build inputs in {distro} failed ({status})");
    }
    written.context("cannot stream the build inputs into the distro")
}
