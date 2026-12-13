use std::{
    env,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::Command,
};

use tracing::info;
use wisp_core::Paths;

use crate::services::docker::Target;

pub const WINDOWS_TERMINAL: &str = "wt.exe";
const DOCKER: &str = "docker.exe";
/// Starts bash when the image has it, sh otherwise. Windows Terminal splits its command line at
/// `;`, so the script must not contain one.
const SHELL_SCRIPT: &str = "command -v bash >/dev/null 2>&1 && exec bash || exec sh";
#[cfg(windows)]
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

#[derive(Debug, thiserror::Error)]
#[error("cannot start {program}: {source}")]
pub struct TerminalError {
    program: String,
    #[source]
    source: io::Error,
}

/// What [`TerminalLauncher::launch`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Without Windows Terminal, docker.exe gets a console window of its own (conhost, or the
    /// default terminal application).
    pub new_console: bool,
}

/// Opens `docker exec -it <id>` with a shell in a terminal window. It runs the bundled docker
/// CLI against wispd's engine pipe directly, so it works whatever docker context is current.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLauncher {
    pub docker: PathBuf,
    /// The engine endpoint, like the `wisp` docker context: `npipe:////./pipe/wisp_engine`.
    pub host: String,
    pub windows_terminal: Option<PathBuf>,
}

/// `wt.exe` in `WindowsApps` is an app execution alias, a reparse point that `is_file` cannot
/// follow.
fn is_program(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_dir())
}

/// The first `name` in the `PATH`-like list `dirs`.
pub fn find_on_path(dirs: Option<&std::ffi::OsStr>, name: &str) -> Option<PathBuf> {
    env::split_paths(dirs?)
        .map(|dir| dir.join(name))
        .find(|path| is_program(path))
}

/// The bundled CLI: `%LOCALAPPDATA%\Wisp\bin` when installed, next to the GUI in a dev build.
pub fn bundled_docker(paths: &Paths) -> Option<PathBuf> {
    [
        paths.bin_dir(),
        paths.resources_dir.join("bin"),
        paths.resources_dir.clone(),
    ]
    .into_iter()
    .map(|dir| dir.join(DOCKER))
    .find(|path| is_program(path))
}

impl TerminalLauncher {
    pub fn detect(paths: &Paths, docker_pipe: &str) -> Self {
        let path = env::var_os("PATH");
        Self {
            docker: bundled_docker(paths)
                .or_else(|| find_on_path(path.as_deref(), DOCKER))
                .unwrap_or_else(|| PathBuf::from(DOCKER)),
            host: format!("npipe:////./pipe/{docker_pipe}"),
            windows_terminal: find_on_path(path.as_deref(), WINDOWS_TERMINAL),
        }
    }

    fn exec_args(&self, target: &Target) -> Vec<OsString> {
        [
            OsString::from("--host"),
            self.host.clone().into(),
            "exec".into(),
            "-it".into(),
            target.id.clone().into(),
            "sh".into(),
            "-c".into(),
            SHELL_SCRIPT.into(),
        ]
        .into()
    }

    pub fn plan(&self, target: &Target) -> Launch {
        self.console(&target.name, self.exec_args(target))
    }

    fn console(&self, title: &str, command: Vec<OsString>) -> Launch {
        match &self.windows_terminal {
            Some(wt) => {
                let mut args: Vec<OsString> = vec![
                    "new-tab".into(),
                    "--title".into(),
                    format!("{title} (Wisp)").into(),
                    self.docker.clone().into(),
                ];
                args.extend(command);
                Launch {
                    program: wt.clone(),
                    args,
                    new_console: false,
                }
            }
            None => Launch {
                program: self.docker.clone(),
                args: command,
                new_console: true,
            },
        }
    }

    /// `processes` is the confirmed `docker debug`-style mode (GH-228): it joins the target's
    /// PID namespace as root with only `SYS_PTRACE`, enough to list and signal its processes
    /// and to read its files under `/proc/1/root`.
    fn toolbox_plan(&self, id: &str, image: &str, processes: bool) -> io::Result<Launch> {
        let valid = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid(id) || !image.strip_prefix("sha256:").is_some_and(valid) {
            return Err(io::Error::other(
                "Cannot verify the container or toolbox image ID.",
            ));
        }
        let network = format!("--network=container:{id}");
        let pid = format!("--pid=container:{id}");
        let mut command = vec![
            "--host",
            &self.host,
            "run",
            "--rm",
            "--pull=never",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--pids-limit=64",
            "--memory=64m",
            "--no-healthcheck",
            &network,
        ];
        if processes {
            command.extend([&*pid, "--cap-add=SYS_PTRACE", "--user=0:0"]);
        } else {
            command.push("--user=65534:65534");
        }
        command.extend(["--entrypoint=/bin/sh", "-it", image, "-i"]);
        let command = command.into_iter().map(OsString::from).collect();
        Ok(self.console(&format!("Toolbox for {}", &id[..12]), command))
    }

    pub(crate) fn toolbox(&self, id: &str, image: &str, processes: bool) -> io::Result<()> {
        spawn(&self.toolbox_plan(id, image, processes)?)
            .map_err(|_| io::Error::other("Cannot open a terminal for the toolbox."))
    }

    pub fn launch(&self, target: &Target) -> Result<(), TerminalError> {
        let plan = self.plan(target);
        info!(program = %plan.program.display(), id = target.id, "opening a terminal");
        spawn(&plan).map_err(|source| TerminalError {
            program: display_name(&plan.program),
            source,
        })
    }
}

fn display_name(program: &Path) -> String {
    program.file_name().map_or_else(
        || program.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn spawn(plan: &Launch) -> io::Result<()> {
    let mut command = Command::new(&plan.program);
    command.args(&plan.args);
    #[cfg(windows)]
    if plan.new_console {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NEW_CONSOLE);
    }
    command.spawn().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        Target {
            id: "0123abcd".to_owned(),
            name: "web".to_owned(),
        }
    }

    fn launcher(wt: Option<&str>) -> TerminalLauncher {
        TerminalLauncher {
            docker: PathBuf::from(r"C:\Wisp\bin\docker.exe"),
            host: "npipe:////./pipe/wisp_engine".to_owned(),
            windows_terminal: wt.map(PathBuf::from),
        }
    }

    fn args(launch: &Launch) -> Vec<String> {
        launch
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn toolbox_uses_only_the_selected_network_and_an_existing_disposable_image() {
        let terminal = launcher(None);
        let id = "b".repeat(64);
        let image = format!("sha256:{}", "a".repeat(64));
        let command = args(&terminal.toolbox_plan(&id, &image, false).unwrap());
        assert!(command.contains(&format!("--network=container:{id}")));
        assert!(command.contains(&image));
        for arg in [
            "--rm",
            "--pull=never",
            "--read-only",
            "--cap-drop=ALL",
            "--user=65534:65534",
        ] {
            assert!(command.iter().any(|a| a == arg));
        }
        assert!(
            !command
                .iter()
                .any(|a| a.starts_with("--pid=") || a.starts_with("--mount")),
        );
        assert!(terminal.toolbox_plan("other;bad", &image, false).is_err());
        assert!(terminal.toolbox_plan(&id, "busybox", true).is_err());
    }

    #[test]
    fn the_process_toolbox_adds_only_the_pid_namespace_and_ptrace() {
        let terminal = launcher(None);
        let id = "b".repeat(64);
        let image = format!("sha256:{}", "a".repeat(64));
        let plain = args(&terminal.toolbox_plan(&id, &image, false).unwrap());
        let shared = args(&terminal.toolbox_plan(&id, &image, true).unwrap());
        let added: Vec<_> = shared.iter().filter(|a| !plain.contains(a)).collect();
        assert_eq!(
            added,
            [
                &format!("--pid=container:{id}"),
                "--cap-add=SYS_PTRACE",
                "--user=0:0"
            ],
        );
        let removed: Vec<_> = plain.iter().filter(|a| !shared.contains(a)).collect();
        assert_eq!(removed, ["--user=65534:65534"]);
        for arg in [
            "--cap-drop=ALL",
            "--read-only",
            "--security-opt=no-new-privileges",
        ] {
            assert!(shared.iter().any(|a| a == arg));
        }
        assert!(
            !shared
                .iter()
                .any(|a| a.starts_with("--mount") || a == "--privileged"),
        );
    }

    #[test]
    fn windows_terminal_opens_a_tab_with_docker_exec() {
        let launch = launcher(Some(r"C:\apps\wt.exe")).plan(&target());
        assert_eq!(launch.program, PathBuf::from(r"C:\apps\wt.exe"));
        assert!(!launch.new_console);
        assert_eq!(
            args(&launch),
            [
                "new-tab",
                "--title",
                "web (Wisp)",
                r"C:\Wisp\bin\docker.exe",
                "--host",
                "npipe:////./pipe/wisp_engine",
                "exec",
                "-it",
                "0123abcd",
                "sh",
                "-c",
                SHELL_SCRIPT,
            ],
        );
        assert!(!SHELL_SCRIPT.contains(';'), "wt splits commands at ';'");
    }

    #[test]
    fn without_windows_terminal_docker_gets_its_own_console() {
        let launch = launcher(None).plan(&target());
        assert_eq!(launch.program, PathBuf::from(r"C:\Wisp\bin\docker.exe"));
        assert!(launch.new_console);
        assert_eq!(
            args(&launch)[..5],
            [
                "--host",
                "npipe:////./pipe/wisp_engine",
                "exec",
                "-it",
                "0123abcd",
            ],
        );
    }

    #[test]
    fn finds_programs_on_path_in_order() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(second.path().join(WINDOWS_TERMINAL), b"").unwrap();
        let path = env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(
            find_on_path(Some(&path), WINDOWS_TERMINAL),
            Some(second.path().join(WINDOWS_TERMINAL)),
        );
        std::fs::write(first.path().join(WINDOWS_TERMINAL), b"").unwrap();
        assert_eq!(
            find_on_path(Some(&path), WINDOWS_TERMINAL),
            Some(first.path().join(WINDOWS_TERMINAL)),
        );
        assert_eq!(find_on_path(None, WINDOWS_TERMINAL), None);
    }

    #[test]
    fn prefers_the_bundled_docker_cli() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path().to_owned(), home.path().join("app"));
        assert_eq!(bundled_docker(&paths), None);
        std::fs::create_dir_all(paths.resources_dir.join("bin")).unwrap();
        std::fs::write(paths.resources_dir.join("bin").join(DOCKER), b"").unwrap();
        assert_eq!(
            bundled_docker(&paths),
            Some(paths.resources_dir.join("bin").join(DOCKER)),
        );
        std::fs::create_dir_all(paths.bin_dir()).unwrap();
        std::fs::write(paths.bin_dir().join(DOCKER), b"").unwrap();
        assert_eq!(bundled_docker(&paths), Some(paths.bin_dir().join(DOCKER)));
    }

    /// GH-228 against a real engine: the planned arguments, run without a console, see the
    /// target's processes and files only in the process mode. Needs `busybox:1.37` in the
    /// disposable engine named by `WISP_TEST_ENGINE_PIPE`.
    #[test]
    #[ignore = "requires a disposable Wisp engine"]
    fn live_toolboxes_against_a_disposable_engine() {
        let pipe = std::env::var("WISP_TEST_ENGINE_PIPE").unwrap();
        assert!(pipe.starts_with("wisp-test-"));
        let dist = PathBuf::from(std::env::var_os("WISP_TEST_DIST").unwrap());
        let config = tempfile::tempdir().unwrap();
        let terminal = TerminalLauncher {
            docker: dist.join("bin/docker.exe"),
            host: format!("npipe:////./pipe/{pipe}"),
            windows_terminal: None,
        };
        let docker = |args: &[&str]| {
            std::process::Command::new(&terminal.docker)
                .env("DOCKER_CONFIG", config.path())
                .arg("--host")
                .arg(&terminal.host)
                .args(args)
                .output()
                .unwrap()
        };
        let started = docker(&[
            "run",
            "-d",
            "--rm",
            "--name",
            "wisp-test-toolbox-target",
            "busybox:1.37",
            "sh",
            "-c",
            "echo secret > /marker && exec sleep 300",
        ]);
        assert!(
            started.status.success(),
            "{}",
            String::from_utf8_lossy(&started.stderr),
        );
        let id = String::from_utf8(started.stdout).unwrap().trim().to_owned();
        let image = String::from_utf8(
            docker(&["image", "inspect", "--format", "{{.Id}}", "busybox:1.37"]).stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let probe = "ps -o comm | grep -qx sleep && echo sees-processes; \
                     cat /proc/1/root/marker 2>/dev/null || echo no-files";
        let run = |processes: bool| {
            let mut args = args(&terminal.toolbox_plan(&id, &image, processes).unwrap());
            args.retain(|arg| arg != "-it");
            args.pop();
            args.extend(["-c".to_owned(), probe.to_owned()]);
            let output = std::process::Command::new(&terminal.docker)
                .env("DOCKER_CONFIG", config.path())
                .args(&args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let plain = run(false);
        let shared = run(true);
        docker(&["rm", "-f", &id]);
        assert!(
            plain.contains("no-files") && !plain.contains("sees-processes"),
            "{plain}",
        );
        assert!(
            shared.contains("sees-processes") && shared.contains("secret"),
            "{shared}",
        );
    }
}
