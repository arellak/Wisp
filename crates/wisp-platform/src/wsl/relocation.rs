use std::{
    fs, io,
    path::{Path, PathBuf},
};

use wisp_core::{Paths, config::write_atomic};

use super::{DistroName, WslDisk, WslError, cli, lxss};
use crate::disk::DiskError;

#[derive(Debug, thiserror::Error)]
pub enum MoveError {
    #[error(transparent)]
    Wsl(#[from] WslError),
    #[error(transparent)]
    Disk(#[from] DiskError),
    #[error("cannot access the engine disk location: {0}")]
    Io(#[from] io::Error),
    #[error(
        "choose a new absolute directory on a local drive outside the engine directory, with an existing parent"
    )]
    Destination,
    #[error("the engine distro is running. Stop it and exit wispd before moving the disk")]
    Running,
    #[error(
        "WSL still holds the disk at {0}. The original disk is registered there. Retry with a new destination after WSL releases the disk, for example after a normal Windows restart"
    )]
    Attached(PathBuf),
    #[error(
        "cannot verify the engine disk after a move from {0} to {1}. Check the WSL registration and VHDX before restarting"
    )]
    Unverified(PathBuf, PathBuf),
}

fn record(paths: &Paths, distro: &DistroName) -> PathBuf {
    paths.state_dir().join(format!("{distro}.location"))
}

fn encode(dir: &Path) -> Result<&str, MoveError> {
    dir.to_str()
        .filter(|s| dir.is_absolute() && !s.contains(['\n', '\r']))
        .ok_or(MoveError::Destination)
}

fn read_record(text: &str) -> Result<(&Path, Option<&Path>), MoveError> {
    let mut lines = text.lines();
    let source = Path::new(lines.next().unwrap_or_default());
    let target = lines.next().map(Path::new);
    encode(source)?;
    if let Some(dir) = target {
        encode(dir)?;
    }
    if lines.next().is_some() {
        return Err(MoveError::Destination);
    }
    Ok((source, target))
}

fn resolve_move(
    source: &Path,
    target: &Path,
    registered: Option<&Path>,
    file: &str,
) -> Result<PathBuf, MoveError> {
    for (here, other) in [(source, target), (target, source)] {
        if registered.is_some_and(|path| lxss::same_dir(path, here))
            && here.join(file).is_file()
            && !other.join(file).try_exists()?
        {
            return Ok(here.to_owned());
        }
    }
    Err(MoveError::Unverified(source.to_owned(), target.to_owned()))
}

pub fn install_dir(paths: &Paths, distro: &DistroName) -> Result<PathBuf, MoveError> {
    resolve_install_dir(paths, distro, false)
}

/// The folder of the engine's disk, for checks that only need its drive. `wisp disk move` can
/// put it on another drive than the data directory; a move that cannot be verified counts as
/// not made.
pub fn disk_dir(paths: &Paths, distro: &DistroName) -> PathBuf {
    install_dir(paths, distro).unwrap_or_else(|_| paths.distro_dir())
}

/// Only the daemon holds the instance lock and may finalize a recovered move. A future
/// purge can then leave the engine unregistered without making recovery ambiguous.
pub(super) fn resolve_install_dir(
    paths: &Paths,
    distro: &DistroName,
    finalize: bool,
) -> Result<PathBuf, MoveError> {
    let path = record(paths, distro);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(paths.distro_dir()),
        Err(e) => return Err(e.into()),
    };
    let (source, target) = read_record(&text)?;
    let Some(target) = target else {
        return Ok(source.to_owned());
    };
    let base = lxss::base_path(distro)?;
    let file = lxss::vhd_file_name(distro)?.unwrap_or_else(|| "ext4.vhdx".to_owned());
    let actual = resolve_move(source, target, base.as_deref(), &file)?;
    if finalize {
        write_atomic(&path, encode(&actual)?.as_bytes())?;
    }
    Ok(actual)
}

fn check_target(source: &Path, target: &Path) -> Result<(), MoveError> {
    encode(target)?;
    #[cfg(windows)]
    if !matches!(target.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
    {
        return Err(MoveError::Destination);
    }
    let parent = target.parent().ok_or(MoveError::Destination)?;
    if target.file_name().is_none() || !parent.is_dir() || target.try_exists()? {
        return Err(MoveError::Destination);
    }
    let source = source.canonicalize()?;
    if parent
        .canonicalize()?
        .ancestors()
        .any(|dir| lxss::same_dir(dir, &source))
    {
        return Err(MoveError::Destination);
    }
    Ok(())
}

/// The caller holds the daemon's single-instance listener until WSL and the location record agree.
pub async fn move_disk(paths: &Paths, distro: &DistroName, target: &Path) -> Result<(), MoveError> {
    let source = std::path::absolute(install_dir(paths, distro)?)?;
    lxss::ensure_managed(distro, &source)?;
    check_target(&source, target)?;
    if cli::is_running(distro).await? {
        return Err(MoveError::Running);
    }
    let disk = WslDisk::new(distro.clone(), source.clone());
    if !disk.path()?.is_some_and(|path| path.is_file()) {
        return Err(DiskError::NotInstalled(distro.to_string()).into());
    }
    // A second line records the only other allowed location if the CLI exits during the move.
    let path = record(paths, distro);
    let intent = format!("{}\n{}", encode(&source)?, encode(target)?);
    write_atomic(&path, intent.as_bytes())?;
    let result = cli::move_distro(distro, target).await;
    let actual = install_dir(paths, distro)?;
    write_atomic(&path, encode(&actual)?.as_bytes())?;
    if let Err(error) = result {
        if error.has_code("ERROR_SHARING_VIOLATION") && lxss::same_dir(&actual, &source) {
            return Err(MoveError::Attached(source));
        }
        return Err(error.into());
    }
    if !lxss::same_dir(&actual, target) {
        return Err(MoveError::Unverified(source, target.to_owned()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_new_directory_outside_the_disk_is_accepted() {
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("old");
        fs::create_dir(&source).unwrap();
        for bad in [
            PathBuf::from("relative"),
            source.clone(),
            source.join("nested"),
            home.path().join("absent/new"),
        ] {
            assert!(check_target(&source, &bad).is_err(), "{bad:?}");
        }
        check_target(&source, &home.path().join("new disk")).unwrap();
    }

    #[test]
    fn interrupted_move_needs_a_single_disk_matching_the_registration() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join("old");
        let new = home.path().join("new");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&new).unwrap();
        let file = "ext4.vhdx";
        let resolve = |base| resolve_move(&old, &new, base, file);
        fs::write(old.join(file), "data").unwrap();
        assert_eq!(resolve(Some(&old)).unwrap(), old);
        fs::rename(old.join(file), new.join(file)).unwrap();
        assert!(resolve(Some(&old)).is_err());
        assert!(resolve(None).is_err());
        assert_eq!(resolve(Some(&new)).unwrap(), new);
        fs::write(old.join(file), "duplicate").unwrap();
        assert!(resolve(Some(&new)).is_err());
    }

    #[test]
    fn records_are_per_distro_and_malformed_records_fail_closed() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path().to_owned(), PathBuf::new());
        let distro = DistroName::new("wisp-test-move").unwrap();
        let path = record(&paths, &distro);
        let target = home.path().join("new disk");
        write_atomic(&path, encode(&target).unwrap().as_bytes()).unwrap();
        assert_eq!(install_dir(&paths, &distro).unwrap(), target);
        assert_eq!(
            install_dir(&paths, &DistroName::default()).unwrap(),
            paths.distro_dir(),
        );
        for text in ["", "relative", "a\nb\nc"] {
            write_atomic(&path, text.as_bytes()).unwrap();
            assert!(install_dir(&paths, &distro).is_err());
        }
    }

    #[test]
    fn the_disk_dir_follows_a_finished_move() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path().join("c"), PathBuf::new());
        let distro = DistroName::new("wisp-test-disk-dir").unwrap();
        assert_eq!(disk_dir(&paths, &distro), paths.distro_dir());
        let moved = home.path().join("d").join("wisp");
        fs::create_dir_all(paths.state_dir()).unwrap();
        write_atomic(&record(&paths, &distro), moved.to_str().unwrap().as_bytes()).unwrap();
        assert_eq!(disk_dir(&paths, &distro), moved);
        write_atomic(&record(&paths, &distro), b"relative").unwrap();
        assert_eq!(disk_dir(&paths, &distro), paths.distro_dir());
    }
}
