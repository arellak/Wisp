use std::{
    path::Path,
    process::{Command, Stdio},
};

/// Shows one of Wisp's own directories in the file manager, creating it first.
pub fn open(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    launcher(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// Opens one of Wisp's own files with its default program.
pub fn open_file(file: &Path) -> std::io::Result<()> {
    launcher(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(windows)]
fn launcher(dir: &Path) -> Command {
    let mut command = Command::new("explorer.exe");
    command.arg(dir);
    command
}

#[cfg(not(windows))]
fn launcher(dir: &Path) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(dir);
    command
}
