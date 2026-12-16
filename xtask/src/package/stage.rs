use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};

/// The folders the MSI installs into, under `%LOCALAPPDATA%\Wisp` (GH-58). `bin` is
/// `Paths::bin_dir()` and the resources dir of the installed binaries, so wispd finds the
/// distro tarball and the CLI finds `cli-plugins` next to itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InstallDir {
    Root,
    Bin,
    Plugins,
}

impl InstallDir {
    pub const ALL: [Self; 3] = [Self::Root, Self::Bin, Self::Plugins];

    pub fn directory_id(self) -> &'static str {
        match self {
            Self::Root => "INSTALLFOLDER",
            Self::Bin => "BINDIR",
            Self::Plugins => "PLUGINDIR",
        }
    }

    pub fn relative(self) -> PathBuf {
        match self {
            Self::Root => PathBuf::new(),
            Self::Bin => PathBuf::from("bin"),
            Self::Plugins => Path::new("bin").join("cli-plugins"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub dir: InstallDir,
    pub name: String,
    pub source: PathBuf,
}

/// Where the parts of the install come from.
#[derive(Debug, Clone)]
pub struct Sources {
    pub workspace: PathBuf,
    pub release: PathBuf,
    pub cli: PathBuf,
    pub notices: PathBuf,
}

/// The distro file name wispd looks for next to itself (`wisp_platform::wsl::BUNDLE_FILE`).
pub const DISTRO_FILE: &str = wisp_platform::wsl::BUNDLE_FILE;

pub(super) fn distro(source: PathBuf) -> Entry {
    Entry {
        dir: InstallDir::Bin,
        name: DISTRO_FILE.to_owned(),
        source,
    }
}

pub fn plan(sources: &Sources) -> Vec<Entry> {
    let entry = |dir, name: &str, source: PathBuf| Entry {
        dir,
        name: name.to_owned(),
        source,
    };
    let exe = |name: &str| format!("{name}.exe");
    let mut entries: Vec<Entry> = ["wispd", "wisp", "wisp-gui"]
        .into_iter()
        .map(|name| entry(InstallDir::Bin, &exe(name), sources.release.join(exe(name))))
        .collect();
    entries.extend(
        ["docker.exe", "docker-credential-wincred.exe"]
            .into_iter()
            .map(|name| entry(InstallDir::Bin, name, sources.cli.join("bin").join(name))),
    );
    entries.push(entry(
        InstallDir::Bin,
        "wisp-wsl.sh",
        sources.workspace.join("installer").join("wisp-wsl.sh"),
    ));
    entries.extend(
        ["docker-compose.exe", "docker-buildx.exe"]
            .into_iter()
            .map(|name| {
                entry(
                    InstallDir::Plugins,
                    name,
                    sources.cli.join("cli-plugins").join(name),
                )
            }),
    );
    entries.extend([
        entry(
            InstallDir::Root,
            "LICENSE.txt",
            sources.workspace.join("LICENSE"),
        ),
        entry(
            InstallDir::Root,
            "NOTICE.txt",
            sources.workspace.join("NOTICE"),
        ),
        entry(
            InstallDir::Root,
            "THIRD_PARTY_NOTICES.md",
            sources.notices.clone(),
        ),
    ]);
    entries
}

/// Copies every entry into a fresh `stage` directory.
pub fn stage(entries: &[Entry], stage: &Path) -> anyhow::Result<()> {
    if stage.exists() {
        fs::remove_dir_all(stage).with_context(|| format!("cannot clear {}", stage.display()))?;
    }
    append(entries, stage)
}

pub(super) fn append(entries: &[Entry], stage: &Path) -> anyhow::Result<()> {
    for entry in entries {
        if !entry.source.is_file() {
            bail!("{} is missing", entry.source.display());
        }
        let dir = stage.join(entry.dir.relative());
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let dest = dir.join(&entry.name);
        fs::copy(&entry.source, &dest).with_context(|| {
            format!(
                "cannot copy {} to {}",
                entry.source.display(),
                dest.display(),
            )
        })?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedFile {
    pub dir: InstallDir,
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
}

impl StagedFile {
    pub fn relative(&self) -> PathBuf {
        self.dir.relative().join(&self.name)
    }
}

/// The files in a staged tree, in install folder and name order. Anything outside the known
/// folders is an error, so the MSI and the stage cannot drift apart.
pub fn scan(stage: &Path) -> anyhow::Result<Vec<StagedFile>> {
    let mut files = Vec::new();
    for dir in InstallDir::ALL {
        let path = stage.join(dir.relative());
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("cannot list {}", path.display()))?;
            let file_type = entry.file_type()?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|name| anyhow::anyhow!("{name:?} is not UTF-8"))?;
            if file_type.is_dir() {
                let known = InstallDir::ALL
                    .iter()
                    .any(|other| other.relative() == dir.relative().join(&name));
                if !known {
                    bail!("unexpected folder {} in the stage", entry.path().display());
                }
                continue;
            }
            files.push(StagedFile {
                dir,
                size: entry.metadata()?.len(),
                path: entry.path(),
                name,
            });
        }
    }
    files.sort_by(|a, b| (a.dir, &a.name).cmp(&(b.dir, &b.name)));
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(root: &Path) -> Sources {
        Sources {
            workspace: root.join("ws"),
            release: root.join("release"),
            cli: root.join("dist"),
            notices: root.join("notices.md"),
        }
    }

    #[test]
    fn plans_the_documented_layout() {
        let mut entries = vec![distro(PathBuf::from("wisp-distro-0.1.1.tar.gz"))];
        entries.extend(plan(&sources(Path::new("/x"))));
        let layout: Vec<String> = entries
            .iter()
            .map(|entry| {
                entry
                    .dir
                    .relative()
                    .join(&entry.name)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            layout,
            [
                "bin/wisp-distro.tar.gz",
                "bin/wispd.exe",
                "bin/wisp.exe",
                "bin/wisp-gui.exe",
                "bin/docker.exe",
                "bin/docker-credential-wincred.exe",
                "bin/wisp-wsl.sh",
                "bin/cli-plugins/docker-compose.exe",
                "bin/cli-plugins/docker-buildx.exe",
                "LICENSE.txt",
                "NOTICE.txt",
                "THIRD_PARTY_NOTICES.md",
            ],
        );
    }

    #[test]
    fn stages_and_scans_back() {
        let dir = tempfile::tempdir().unwrap();
        let bundles = [distro(dir.path().join("wisp-distro-0.1.1.tar.gz"))];
        let entries = plan(&sources(dir.path()));
        for entry in bundles.iter().chain(&entries) {
            fs::create_dir_all(entry.source.parent().unwrap()).unwrap();
            fs::write(&entry.source, &entry.name).unwrap();
        }
        let stage_dir = dir.path().join("stage");
        fs::create_dir_all(stage_dir.join("leftover")).unwrap();
        stage(&bundles, &stage_dir).unwrap();
        append(&entries, &stage_dir).unwrap();
        let files = scan(&stage_dir).unwrap();
        assert_eq!(files.len(), entries.len() + bundles.len());
        assert_eq!(files[0].dir, InstallDir::Root);
        let distro = files.iter().find(|f| f.name == DISTRO_FILE).unwrap();
        assert_eq!(distro.size, DISTRO_FILE.len() as u64);
    }

    #[test]
    fn a_missing_input_fails_the_stage() {
        let dir = tempfile::tempdir().unwrap();
        let entries = plan(&sources(dir.path()));
        let err = stage(&entries, &dir.path().join("stage")).unwrap_err();
        assert!(err.to_string().contains("wispd.exe is missing"), "{err}");
    }

    #[test]
    fn an_unknown_folder_in_the_stage_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("bin").join("extra")).unwrap();
        assert!(scan(dir.path()).is_err());
    }
}
