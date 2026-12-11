use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail};

use super::versions::Wix;
use crate::{
    download::{Artifact, fetch},
    util::run_status,
};

/// ICEs that flag deliberate choices: ICE61 the same-version major upgrade that lets a rebuild
/// replace an install, ICE91 files in the per-user profile, which is the point of a per-user MSI.
pub const SUPPRESSED_ICES: [&str; 2] = ["ICE61", "ICE91"];

/// The pinned WiX toolset, unpacked from its nuget packages into `.cache/wix/<version>`.
pub struct WixToolset {
    exe: PathBuf,
    extensions: [PathBuf; 2],
}

impl WixToolset {
    pub fn prepare(wix: &Wix, downloads: &Path, cache: &Path) -> anyhow::Result<Self> {
        let home = cache.join("wix").join(&wix.version);
        let tool = unpack(&wix.tool, downloads, &home.join("tool"))?;
        let ui = unpack(&wix.ui, downloads, &home.join("ui"))?;
        let util = unpack(&wix.util, downloads, &home.join("util"))?;
        Ok(Self {
            exe: tool
                .join("tools")
                .join("net6.0")
                .join("any")
                .join("wix.exe"),
            extensions: [
                ui.join("wixext5").join("WixToolset.UI.wixext.dll"),
                util.join("wixext5").join("WixToolset.Util.wixext.dll"),
            ],
        })
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.env("DOTNET_CLI_TELEMETRY_OPTOUT", "1");
        cmd
    }

    pub fn build(
        &self,
        arch: crate::arch::Arch,
        sources: &[PathBuf],
        defines: &[(&str, String)],
        intermediate: &Path,
        out: &Path,
    ) -> anyhow::Result<()> {
        let mut cmd = self.command();
        cmd.args(["build", "-arch", arch.label(), "-pdbtype", "none"]);
        for extension in &self.extensions {
            cmd.arg("-ext").arg(extension);
        }
        for (name, value) in defines {
            cmd.arg("-d").arg(format!("{name}={value}"));
        }
        cmd.arg("-intermediatefolder").arg(intermediate);
        cmd.arg("-o").arg(out);
        cmd.args(sources);
        if !run_status(cmd).context("cannot run wix.exe; it needs the .NET runtime 6 or later")? {
            bail!("wix build failed");
        }
        Ok(())
    }

    /// ICE validation through Windows Installer; any warning or error fails.
    pub fn validate(&self, msi: &Path) -> anyhow::Result<()> {
        let mut cmd = self.command();
        cmd.args(["msi", "validate"]);
        for ice in SUPPRESSED_ICES {
            cmd.args(["-sice", ice]);
        }
        cmd.arg(msi);
        let output = cmd.output().context("cannot run wix msi validate")?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let findings: Vec<&str> = text
            .lines()
            .filter(|line| line.contains(": warning ") || line.contains(": error "))
            .collect();
        if !output.status.success() || !findings.is_empty() {
            bail!("ICE validation of {} failed:\n{text}", msi.display());
        }
        Ok(())
    }

    pub fn decompile(&self, msi: &Path, out: &Path) -> anyhow::Result<String> {
        let mut cmd = self.command();
        cmd.args(["msi", "decompile"]).arg(msi).arg("-o").arg(out);
        if !run_status(cmd)? {
            bail!("wix msi decompile failed");
        }
        fs::read_to_string(out).with_context(|| format!("cannot read {}", out.display()))
    }
}

/// Unpacks a pinned .nupkg once; a marker with its sha256 makes a changed pin unpack again.
fn unpack(package: &Artifact, downloads: &Path, dest: &Path) -> anyhow::Result<PathBuf> {
    let marker = dest.join(".wisp-sha256");
    if fs::read_to_string(&marker).is_ok_and(|text| text.trim() == package.sha256) {
        return Ok(dest.to_path_buf());
    }
    let archive = fetch(package, downloads)?;
    if dest.exists() {
        fs::remove_dir_all(dest).with_context(|| format!("cannot clear {}", dest.display()))?;
    }
    let file =
        File::open(&archive).with_context(|| format!("cannot open {}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file)
        .with_context(|| format!("{} is not a nuget package", archive.display()))?;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        let Some(relative) = entry.enclosed_name() else {
            bail!("{} holds an unsafe path", archive.display());
        };
        let path = dest.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out =
            File::create(&path).with_context(|| format!("cannot create {}", path.display()))?;
        io::copy(&mut entry, &mut out)
            .with_context(|| format!("cannot unpack {}", path.display()))?;
    }
    fs::write(&marker, &package.sha256)?;
    Ok(dest.to_path_buf())
}
