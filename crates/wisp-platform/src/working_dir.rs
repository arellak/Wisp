//! Shortcuts start Wisp in its bin folder, next to `docker-credential-wincred.exe`. Go refuses a
//! helper found in the working directory (GH-282), so children must not inherit that folder.

use std::{
    env, io,
    path::{Path, PathBuf},
};

pub fn leave_exe_dir() -> io::Result<()> {
    let exe = env::current_exe()?;
    let cwd = env::current_dir()?;
    let home = env::var_os("USERPROFILE").map(PathBuf::from);
    if let Some(target) = destination(&cwd, &exe, home, env::temp_dir()) {
        env::set_current_dir(target)?;
    }
    Ok(())
}

fn destination(cwd: &Path, exe: &Path, home: Option<PathBuf>, temp: PathBuf) -> Option<PathBuf> {
    let dir = exe.parent()?;
    same(cwd, dir).then(|| home.filter(|home| home.is_dir()).unwrap_or(temp))
}

fn same(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exe_folder_is_left_for_the_profile() {
        let bin = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let exe = bin.path().join("wisp-gui.exe");
        assert_eq!(
            destination(
                bin.path(),
                &exe,
                Some(home.path().to_path_buf()),
                env::temp_dir(),
            ),
            Some(home.path().to_path_buf()),
        );
    }

    #[test]
    fn a_missing_profile_falls_back_to_temp() {
        let bin = tempfile::tempdir().unwrap();
        let exe = bin.path().join("wispd.exe");
        let gone = bin.path().join("no-such-profile");
        assert_eq!(
            destination(bin.path(), &exe, Some(gone), env::temp_dir()),
            Some(env::temp_dir()),
        );
    }

    #[test]
    fn any_other_folder_is_kept() {
        let bin = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let exe = bin.path().join("wisp-gui.exe");
        assert_eq!(
            destination(project.path(), &exe, None, env::temp_dir()),
            None,
        );
    }
}
