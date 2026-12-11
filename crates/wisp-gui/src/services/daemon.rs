use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(windows)]
const DAEMON_EXE: &str = "wispd.exe";
#[cfg(not(windows))]
const DAEMON_EXE: &str = "wispd";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonLauncher {
    program: PathBuf,
    endpoint: Option<String>,
}

impl DaemonLauncher {
    pub fn new(program: PathBuf, endpoint: Option<String>) -> Self {
        Self { program, endpoint }
    }

    pub fn next_to(exe_dir: &Path, endpoint: Option<String>) -> Option<Self> {
        let program = exe_dir.join(DAEMON_EXE);
        program.is_file().then(|| Self::new(program, endpoint))
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn launch(&self) -> io::Result<()> {
        let mut command = Command::new(&self.program);
        if let Some(endpoint) = &self.endpoint {
            command.args(["--endpoint", endpoint]);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        detach(&mut command);
        command.spawn().map(drop)
    }
}

#[cfg(windows)]
fn detach(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(windows))]
fn detach(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_daemon_next_to_the_app() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(DaemonLauncher::next_to(dir.path(), None), None);

        std::fs::write(dir.path().join(DAEMON_EXE), b"").unwrap();
        let launcher = DaemonLauncher::next_to(dir.path(), Some("wisp-test-x".to_owned())).unwrap();
        assert_eq!(launcher.program(), dir.path().join(DAEMON_EXE));
    }
}
