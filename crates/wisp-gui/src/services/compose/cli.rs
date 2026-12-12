use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

use wisp_core::Paths;

use crate::services::terminal::{bundled_docker, find_on_path};

const COMPOSE: &str = "docker-compose.exe";
const DOCKER: &str = "docker.exe";
/// Lines read from the end of each service's log when the project's log opens.
pub const LOG_TAIL: usize = 500;

/// What a project action runs, as `docker compose <args>` would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeOp {
    Up,
    Pull,
    Restart,
    Stop,
    Down { volumes: bool },
}

impl ComposeOp {
    pub fn args(self) -> &'static [&'static str] {
        match self {
            Self::Up => &["up", "--detach"],
            Self::Pull => &["pull"],
            Self::Restart => &["restart"],
            Self::Stop => &["stop"],
            Self::Down { volumes: false } => &["down"],
            Self::Down { volumes: true } => &["down", "--volumes"],
        }
    }

    /// Up and pull read the services from the compose files; the others find the project's
    /// containers, networks and volumes by their labels, so they work without the files.
    pub fn needs_files(self) -> bool {
        matches!(self, Self::Up | Self::Pull)
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Up => "Up",
            Self::Pull => "Pull",
            Self::Restart => "Restart",
            Self::Stop => "Stop",
            Self::Down { .. } => "Down",
        }
    }
}

/// A project as its containers' labels describe it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectRef {
    pub name: String,
    pub files: Vec<PathBuf>,
    pub working_dir: Option<PathBuf>,
}

impl ProjectRef {
    /// Whether every compose file the project was started from still exists.
    pub fn files_exist(&self) -> bool {
        !self.files.is_empty() && self.files.iter().all(|file| file.is_file())
    }

    /// `-p <name>`, plus the files and the working directory while they exist. Without them,
    /// compose works from the labels alone.
    fn project_args(&self, with_files: bool) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["--project-name".into(), self.name.clone().into()];
        if with_files {
            for file in &self.files {
                args.push("--file".into());
                args.push(file.clone().into());
            }
            if let Some(dir) = self.working_dir.as_ref().filter(|dir| dir.is_dir()) {
                args.push("--project-directory".into());
                args.push(dir.clone().into());
            }
        }
        args
    }
}

/// A command line ready to spawn; `host` goes into `DOCKER_HOST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandLine {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub host: String,
}

impl CommandLine {
    /// How the command reads in a terminal: `docker compose …` with quoted paths.
    pub fn display(&self) -> String {
        let mut words = vec!["docker".to_owned(), "compose".to_owned()];
        let skip = usize::from(
            self.args
                .first()
                .is_some_and(|first| first.to_string_lossy() == "compose"),
        );
        words.extend(
            self.args
                .iter()
                .skip(skip)
                .map(|arg| quote(&arg.to_string_lossy())),
        );
        words.join(" ")
    }
}

fn quote(word: &str) -> String {
    if !word.is_empty() && !word.contains([' ', '"', '\'', '\t']) {
        return word.to_owned();
    }
    format!("\"{}\"", word.replace('"', "\\\""))
}

/// The compose CLI that ships with Wisp (#29): the standalone `docker-compose.exe`, or the
/// plugin through `docker.exe compose`. It talks to wispd's engine pipe directly, so it works
/// whatever docker context is current.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeCli {
    pub program: PathBuf,
    /// `compose` when `program` is docker.exe.
    pub plugin: bool,
    pub host: String,
}

fn plugin_dirs(paths: &Paths) -> Vec<PathBuf> {
    let mut dirs = vec![
        paths.bin_dir(),
        paths.resources_dir.join("cli-plugins"),
        paths.resources_dir.clone(),
    ];
    if let Some(home) = env::var_os("USERPROFILE").filter(|home| !home.is_empty()) {
        dirs.push(Path::new(&home).join(".docker").join("cli-plugins"));
    }
    dirs
}

impl ComposeCli {
    pub fn detect(paths: &Paths, docker_pipe: &str) -> Self {
        let host = format!("npipe:////./pipe/{docker_pipe}");
        let path = env::var_os("PATH");
        let standalone = plugin_dirs(paths)
            .into_iter()
            .map(|dir| dir.join(COMPOSE))
            .find(|file| file.is_file())
            .or_else(|| find_on_path(path.as_deref(), COMPOSE));
        match standalone {
            Some(program) => Self {
                program,
                plugin: false,
                host,
            },
            None => Self {
                program: bundled_docker(paths)
                    .or_else(|| find_on_path(path.as_deref(), DOCKER))
                    .unwrap_or_else(|| PathBuf::from(DOCKER)),
                plugin: true,
                host,
            },
        }
    }

    fn command(
        &self,
        project: &ProjectRef,
        with_files: bool,
        ansi: &str,
        rest: &[&str],
    ) -> CommandLine {
        let mut args: Vec<OsString> = Vec::new();
        if self.plugin {
            args.push("compose".into());
        }
        args.extend(["--ansi", ansi].map(OsString::from));
        if ansi == "never" {
            args.extend(["--progress", "plain"].map(OsString::from));
        }
        args.extend(project.project_args(with_files));
        args.extend(rest.iter().map(OsString::from));
        CommandLine {
            program: self.program.clone(),
            args,
            host: self.host.clone(),
        }
    }

    pub(super) fn check(&self, project: &ProjectRef) -> CommandLine {
        self.command(project, true, "never", &["config", "--quiet"])
    }

    pub fn action(&self, project: &ProjectRef, op: ComposeOp) -> CommandLine {
        let with_files = op.needs_files() || project.files_exist();
        self.command(project, with_files, "never", op.args())
    }

    /// The project's combined log, each line prefixed with its service in a color of its own.
    pub fn logs(&self, project: &ProjectRef) -> CommandLine {
        let tail = LOG_TAIL.to_string();
        self.command(
            project,
            false,
            "always",
            &["logs", "--follow", "--tail", &tail],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(plugin: bool) -> ComposeCli {
        ComposeCli {
            program: PathBuf::from(if plugin { "docker.exe" } else { COMPOSE }),
            plugin,
            host: "npipe:////./pipe/wisp_engine".to_owned(),
        }
    }

    fn strings(line: &CommandLine) -> Vec<String> {
        line.args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn actions_pass_the_files_and_the_working_dir_while_they_exist() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("mein Projekt äöü");
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("compose.yaml");
        std::fs::write(&file, "services: {}\n").unwrap();
        let project = ProjectRef {
            name: "shop".to_owned(),
            files: vec![file.clone()],
            working_dir: Some(folder.clone()),
        };
        assert!(project.files_exist());
        let up = cli(false).action(&project, ComposeOp::Up);
        let file_text = file.display().to_string();
        let folder_text = folder.display().to_string();
        assert_eq!(
            strings(&up),
            [
                "--ansi",
                "never",
                "--progress",
                "plain",
                "--project-name",
                "shop",
                "--file",
                file_text.as_str(),
                "--project-directory",
                folder_text.as_str(),
                "up",
                "--detach",
            ],
        );
        assert_eq!(up.host, "npipe:////./pipe/wisp_engine");
        assert!(
            up.display().ends_with(&format!(
                "--project-directory \"{folder_text}\" up --detach",
            )),
            "{}",
            up.display(),
        );
    }

    #[test]
    fn without_the_files_only_the_project_name_is_passed() {
        let project = ProjectRef {
            name: "gone".to_owned(),
            files: vec![PathBuf::from(r"Z:\nowhere\compose.yaml")],
            working_dir: Some(PathBuf::from(r"Z:\nowhere")),
        };
        assert!(!project.files_exist());
        let down = cli(true).action(&project, ComposeOp::Down { volumes: true });
        assert_eq!(
            strings(&down),
            [
                "compose",
                "--ansi",
                "never",
                "--progress",
                "plain",
                "--project-name",
                "gone",
                "down",
                "--volumes",
            ],
        );
        assert_eq!(
            down.display(),
            "docker compose --ansi never --progress plain --project-name gone down --volumes",
        );
        assert!(
            strings(&cli(true).action(&project, ComposeOp::Up)).contains(&"--file".to_owned()),
            "up needs the files; compose reports that they are missing",
        );
    }

    #[test]
    fn logs_follow_with_colors() {
        let project = ProjectRef {
            name: "shop".to_owned(),
            ..ProjectRef::default()
        };
        for plugin in [false, true] {
            let logs = strings(&cli(plugin).logs(&project));
            let at = usize::from(plugin);
            assert_eq!(logs[at..at + 2], ["--ansi", "always"]);
            assert!(
                !logs.contains(&"--progress".to_owned()),
                "compose refuses plain progress with forced colors",
            );
            assert!(logs.ends_with(&[
                "logs".to_owned(),
                "--follow".to_owned(),
                "--tail".to_owned(),
                "500".to_owned(),
            ]));
        }
    }

    #[test]
    fn only_up_and_pull_need_the_files() {
        assert!(ComposeOp::Up.needs_files() && ComposeOp::Pull.needs_files());
        for op in [
            ComposeOp::Restart,
            ComposeOp::Stop,
            ComposeOp::Down { volumes: false },
        ] {
            assert!(!op.needs_files(), "{op:?}");
        }
    }
}
