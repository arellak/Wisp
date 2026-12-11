use std::{path::PathBuf, process::Stdio, time::Duration};

use tokio::process::Command;
use tracing::warn;
use wisp_core::Paths;
use wisp_platform::tray::{CommandId, MenuEntry};

use crate::containers::RunningContainer;

// Bound the number of native popup handles on hosts with large Compose projects.
const MAX_SUBMENUS: usize = 50;
const STOP: CommandId = 1;
const RESTART: CommandId = 2;
const LOGS: CommandId = 3;

pub fn menu(running: &[RunningContainer]) -> MenuEntry {
    let mut entries: Vec<_> = running
        .iter()
        .take(MAX_SUBMENUS)
        .map(|container| {
            let item = |id, label: &str| MenuEntry::Item {
                id,
                label: label.to_owned(),
                target: Some(container.id.clone()),
                enabled: true,
                default: false,
            };
            MenuEntry::Submenu {
                label: container.name.replace('&', "&&"),
                entries: vec![
                    item(LOGS, "Open logs"),
                    item(RESTART, "Restart"),
                    item(STOP, "Stop"),
                ],
            }
        })
        .collect();
    if running.len() > MAX_SUBMENUS {
        entries.push(MenuEntry::Item {
            id: super::Action::Open.id(),
            label: format!("Open Wisp for all {} containers", running.len()),
            target: None,
            enabled: true,
            default: false,
        });
    }
    MenuEntry::Submenu {
        label: "Containers".into(),
        entries,
    }
}

pub struct ContainerCli {
    exe: PathBuf,
    host: String,
}

impl ContainerCli {
    pub fn detect(paths: &Paths, pipe: Option<&str>) -> Option<Self> {
        let exe = [
            paths.bin_dir(),
            paths.resources_dir.join("bin"),
            paths.resources_dir.clone(),
        ]
        .into_iter()
        .map(|dir| dir.join("docker.exe"))
        .find(|path| path.is_absolute() && path.is_file())?;
        let pipe = pipe.unwrap_or(wisp_ipc::DEFAULT_DOCKER_PIPE);
        Some(Self {
            exe,
            host: format!("npipe:////./pipe/{pipe}"),
        })
    }

    fn command(&self, action: CommandId, id: &str) -> Option<Command> {
        let mut cmd = Command::new(&self.exe);
        cmd.env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_HOST")
            .args(["--host", &self.host]);
        match action {
            STOP => cmd.arg("stop"),
            RESTART => cmd.arg("restart"),
            LOGS => cmd.args(["logs", "--tail", "200", "--follow"]),
            _ => return None,
        };
        cmd.arg(id);
        #[cfg(windows)]
        {
            const CREATE_NEW_CONSOLE: u32 = 0x10;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(if action == LOGS {
                CREATE_NEW_CONSOLE
            } else {
                CREATE_NO_WINDOW
            });
        }
        if action != LOGS {
            cmd.kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
        }
        Some(cmd)
    }

    pub fn run(&self, action: CommandId, target: &str, running: &[RunningContainer]) {
        if !running.iter().any(|c| c.id == target) {
            return;
        }
        let Some(mut cmd) = self.command(action, target) else {
            return;
        };
        tokio::spawn(async move {
            if action == LOGS {
                if let Err(error) = cmd.spawn() {
                    warn!(%error, "cannot open container logs");
                }
                return;
            }
            match tokio::time::timeout(Duration::from_secs(60), cmd.status()).await {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => warn!(%status, "container action failed"),
                Ok(Err(error)) => warn!(%error, "cannot run container action"),
                Err(_) => warn!("container action timed out"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_actions_keep_the_original_id_after_a_refresh() {
        let mut running = vec![RunningContainer {
            name: "db&web".into(),
            id: "a".repeat(64),
        }];
        let MenuEntry::Submenu { entries, .. } = menu(&running) else {
            panic!()
        };
        running[0].id = "b".repeat(64);
        let MenuEntry::Submenu { label, entries } = &entries[0] else {
            panic!()
        };
        assert_eq!(label, "db&&web");
        assert_eq!(entries.len(), 3);
        for (entry, expected) in entries.iter().zip([LOGS, RESTART, STOP]) {
            let MenuEntry::Item { id, target, .. } = entry else {
                panic!()
            };
            assert_eq!(*id, expected);
            assert_eq!(target.as_ref().unwrap(), &"a".repeat(64));
        }
    }

    #[test]
    fn large_lists_bound_native_submenus_and_offer_the_gui() {
        let list = vec![
            RunningContainer {
                name: "db".into(),
                id: "c".repeat(64)
            };
            MAX_SUBMENUS + 3
        ];
        let MenuEntry::Submenu { entries, .. } = menu(&list) else {
            panic!()
        };
        assert_eq!(entries.len(), MAX_SUBMENUS + 1);
        assert!(
            matches!(entries.last(), Some(MenuEntry::Item { id, target: None, .. }) if *id == super::super::Action::Open.id()),
        );
    }

    #[test]
    fn actions_use_only_bundled_cli_and_the_selected_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().into(), dir.path().into());
        assert!(ContainerCli::detect(&paths, None).is_none());
        std::fs::create_dir_all(paths.bin_dir()).unwrap();
        std::fs::write(paths.bin_dir().join("docker.exe"), b"").unwrap();
        let cli = ContainerCli::detect(&paths, Some("wisp-test-tray")).unwrap();
        let id = "c".repeat(64);
        for (action, verb) in [(STOP, "stop"), (RESTART, "restart"), (LOGS, "logs")] {
            let cmd = cli.command(action, &id).unwrap();
            let args = cmd
                .as_std()
                .get_args()
                .map(|a| a.to_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                &args[..3],
                ["--host", "npipe:////./pipe/wisp-test-tray", verb],
            );
            assert_eq!(args.last().copied(), Some(id.as_str()));
            if action == LOGS {
                assert_eq!(&args[3..6], ["--tail", "200", "--follow"]);
            }
        }
        assert!(cli.command(99, &id).is_none());
    }
}
