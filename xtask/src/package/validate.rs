use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail};

use super::{
    stage::{InstallDir, StagedFile},
    wxs::UPGRADE_CODE,
};
use crate::download::sha256_file;

/// Extracts the MSI with an administrative install (`msiexec /a`): it copies the files to
/// `target` and runs none of the package's custom actions. Nothing is installed or
/// registered, and the user's PATH and registry stay untouched.
pub fn admin_extract(msi: &Path, target: &Path, log: &Path) -> anyhow::Result<PathBuf> {
    if target.exists() {
        fs::remove_dir_all(target).with_context(|| format!("cannot clear {}", target.display()))?;
    }
    fs::create_dir_all(target).with_context(|| format!("cannot create {}", target.display()))?;
    let mut cmd = Command::new("msiexec.exe");
    cmd.arg("/a")
        .arg(msi)
        .arg("/qn")
        .arg(format!("TARGETDIR={}", target.display()))
        .arg("/l*v")
        .arg(log);
    let status = cmd.status().context("cannot run msiexec.exe")?;
    if !status.success() {
        bail!("msiexec /a failed with {status}; see {}", log.display(),);
    }
    find_install_root(target)
}

/// The admin image puts `%LOCALAPPDATA%\Wisp` at `<target>\<LocalAppData short name>\Wisp`.
fn find_install_root(target: &Path) -> anyhow::Result<PathBuf> {
    for entry in fs::read_dir(target)?.filter_map(Result::ok) {
        let candidate = entry.path().join("Wisp");
        if candidate.join("bin").is_dir() {
            return Ok(candidate);
        }
    }
    bail!(
        "the administrative image in {} has no Wisp\\bin",
        target.display(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Difference {
    Missing(PathBuf),
    Unexpected(PathBuf),
    Changed(PathBuf),
}

/// Compares the extracted tree with the stage by relative path and SHA-256.
pub fn compare(staged: &[StagedFile], root: &Path) -> anyhow::Result<Vec<Difference>> {
    let mut extracted: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    collect(root, root, &mut extracted)?;
    let mut differences = Vec::new();
    for file in staged {
        let relative = file.relative();
        match extracted.remove(&relative) {
            None => differences.push(Difference::Missing(relative)),
            Some(path) if sha256_file(&path)? != sha256_file(&file.path)? => {
                differences.push(Difference::Changed(relative));
            }
            Some(_) => {}
        }
    }
    differences.extend(extracted.into_keys().map(Difference::Unexpected));
    Ok(differences)
}

fn collect(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, PathBuf>) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            collect(root, &path, out)?;
        } else {
            let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            out.insert(relative, path);
        }
    }
    Ok(())
}

/// Facts the decompiled package must state; each is a fragment of `wix msi decompile` output.
pub fn expected_facts(version: &str) -> Vec<(&'static str, String)> {
    vec![
        ("upgrade code", format!("UpgradeCode=\"{{{UPGRADE_CODE}}}\"")),
        ("per-user scope", "Scope=\"perUser\"".to_owned()),
        ("version", format!("Version=\"{version}\"")),
        ("major upgrade", "<MajorUpgrade ".to_owned()),
        (
            "user PATH entry",
            "Name=\"PATH\" Part=\"first\" Separator=\";\" Value=\"[BINDIR]\"".to_owned(),
        ),
        ("Start Menu shortcut", "Target=\"[BINDIR]wispd.exe\"".to_owned()),
        ("Wisp logo in Settings", "Id=\"ARPPRODUCTICON\" Value=\"wisp.ico\"".to_owned()),
        ("Wisp logo on the shortcut", "Icon=\"wisp.ico\"".to_owned()),
        (
            "plugin setup",
            "<Custom Action=\"WispPlugins\" Condition=\"NOT REMOVE\"".to_owned(),
        ),
        (
            "cleanup on uninstall only",
            "<Custom Action=\"WispUninstall\" Condition=\"REMOVE~=&quot;ALL&quot; AND NOT UPGRADINGPRODUCTCODE\"".to_owned(),
        ),
        (
            "engine data kept on uninstall by default",
            "uninstall --keep-data --yes".to_owned(),
        ),
        (
            "autostart only on request",
            "<Custom Action=\"WispAutostartOn\" Condition=\"NOT REMOVE AND WISP_AUTOSTART\"".to_owned(),
        ),
        (
            "persist telemetry opt-out before launch",
            "<Custom Action=\"WispDisableTelemetry\" Condition=\"NOT REMOVE AND WISP_NO_TELEMETRY\"".to_owned(),
        ),
        (
            "WSL search",
            "Key=\"SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Lxss\\MSI\"".to_owned(),
        ),
    ]
}

pub fn check_decompiled(xml: &str, version: &str) -> Vec<&'static str> {
    let mut missing: Vec<&'static str> = expected_facts(version)
        .into_iter()
        .filter(|(_, fragment)| !xml.contains(fragment.as_str()))
        .map(|(name, _)| name)
        .collect();
    if xml.contains("ALLUSERS\" Value=\"1\"") || xml.contains("ALLUSERS\" Value=\"2\"") {
        missing.push("no ALLUSERS (a per-machine install would need elevation)");
    }
    missing
}

pub fn layout_listing(staged: &[StagedFile]) -> String {
    let mut out = String::new();
    for dir in InstallDir::ALL {
        for file in staged.iter().filter(|file| file.dir == dir) {
            out.push_str(&format!(
                "    {:>12}  %LOCALAPPDATA%\\Wisp\\{}\n",
                file.size,
                file.relative().display(),
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staged(root: &Path, dir: InstallDir, name: &str, body: &str) -> StagedFile {
        let path = root.join(dir.relative()).join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        StagedFile {
            dir,
            name: name.to_owned(),
            size: body.len() as u64,
            path,
        }
    }

    #[test]
    fn reports_missing_changed_and_unexpected_files() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("stage");
        let image = dir.path().join("image");
        let files = vec![
            staged(&stage, InstallDir::Bin, "wisp.exe", "wisp"),
            staged(&stage, InstallDir::Bin, "wispd.exe", "wispd"),
            staged(&stage, InstallDir::Root, "LICENSE.txt", "gpl"),
        ];
        staged(&image, InstallDir::Bin, "wisp.exe", "wisp");
        staged(&image, InstallDir::Root, "LICENSE.txt", "changed");
        staged(&image, InstallDir::Plugins, "docker-x.exe", "x");
        let differences = compare(&files, &image).unwrap();
        assert_eq!(
            differences,
            [
                Difference::Missing(Path::new("bin").join("wispd.exe")),
                Difference::Changed(PathBuf::from("LICENSE.txt")),
                Difference::Unexpected(Path::new("bin").join("cli-plugins").join("docker-x.exe")),
            ],
        );
    }

    #[test]
    fn an_identical_image_has_no_differences() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("stage");
        let image = dir.path().join("image");
        let files = vec![staged(
            &stage,
            InstallDir::Plugins,
            "docker-compose.exe",
            "c",
        )];
        staged(&image, InstallDir::Plugins, "docker-compose.exe", "c");
        assert!(compare(&files, &image).unwrap().is_empty());
    }

    #[test]
    fn finds_the_wisp_folder_in_an_admin_image() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("LocalApp").join("Wisp").join("bin")).unwrap();
        fs::write(dir.path().join("Wisp.msi"), "").unwrap();
        assert_eq!(
            find_install_root(dir.path()).unwrap(),
            dir.path().join("LocalApp").join("Wisp"),
        );
    }

    #[test]
    fn decompiled_facts_are_checked() {
        let good: String = expected_facts("0.1.0")
            .into_iter()
            .map(|(_, fragment)| fragment)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(check_decompiled(&good, "0.1.0").is_empty());
        let missing = check_decompiled(&good.replace("perUser", "perMachine"), "0.1.0");
        assert_eq!(missing, ["per-user scope"]);
        assert_eq!(check_decompiled(&good, "0.2.0"), ["version"]);
    }
}
