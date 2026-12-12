use super::{Buildx, CommandLine, ProcessRunner, Value};
use std::{io::ErrorKind, path::Path};
use tokio::{fs, io::AsyncReadExt};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BuilderAction {
    Create,
    Stop,
    Remove,
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.len() <= 48
        && name.strip_prefix("wisp-").is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
    {
        Ok(())
    } else {
        Err(
            "Use wisp- followed by lowercase letters, digits or dashes (48 characters maximum)."
                .into(),
        )
    }
}

// Buildx 0.39 stores the node group in instances/<name>. Check locally before
// invoking Buildx. Even an inspect command can dial an unrelated builder.
async fn metadata(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let error = "Cannot verify the local Buildx configuration.";
    let file = match fs::File::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(error.into()),
    };
    const LIMIT: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    file.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| error)?;
    if bytes.len() as u64 > LIMIT {
        return Err(error.into());
    }
    Ok(Some(bytes))
}

async fn ensure_unselected(root: &Path, name: &str) -> Result<(), String> {
    let selected = "Select another builder in Buildx before removing this one.";
    let unknown = "Cannot verify the current Buildx selection.";
    if let Some(data) = metadata(&root.join("current")).await? {
        let current: Value = serde_json::from_slice(&data).map_err(|_| unknown)?;
        if current["Name"]
            .as_str()
            .ok_or(unknown)?
            .eq_ignore_ascii_case(name)
        {
            return Err(selected.into());
        }
    }
    let mut defaults = match fs::read_dir(root.join("defaults")).await {
        Ok(dir) => dir,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(unknown.into()),
    };
    while let Some(entry) = defaults.next_entry().await.map_err(|_| unknown)? {
        if metadata(&entry.path())
            .await?
            .is_some_and(|b| b.eq_ignore_ascii_case(name.as_bytes()))
        {
            return Err(selected.into());
        }
    }
    Ok(())
}

fn check_node(data: &[u8], name: &str, host: &str) -> Result<(), String> {
    let error = "Expected a single docker-container node on this Wisp engine.";
    let group: Value = serde_json::from_slice(data).map_err(|_| error)?;
    let [node] = group["Nodes"].as_array().ok_or(error)?.as_slice() else {
        return Err(error.into());
    };
    if group["Name"] != name
        || group["Driver"] != "docker-container"
        || node["Name"] != format!("{name}0")
        || node["Endpoint"] != host
    {
        return Err(error.into());
    }
    Ok(())
}

impl<R: ProcessRunner> Buildx<R> {
    pub async fn manage(&self, action: BuilderAction, name: &str) -> Result<String, String> {
        let root = match std::env::var_os("BUILDX_CONFIG").filter(|dir| !dir.is_empty()) {
            Some(dir) => dir.into(),
            None => wisp_engine::context::docker_config_dir()
                .map_err(|_| "Cannot find Docker configuration.")?
                .join("buildx"),
        };
        let selected = std::env::var_os("BUILDX_BUILDER");
        self.manage_at(&root, action, name, selected.as_deref())
            .await
    }

    async fn manage_at(
        &self,
        root: &Path,
        action: BuilderAction,
        name: &str,
        selected: Option<&std::ffi::OsStr>,
    ) -> Result<String, String> {
        validate_name(name)?;
        if action == BuilderAction::Remove && self.builder.eq_ignore_ascii_case(name) {
            return Err(
                "This builder is selected in Wisp. Choose another in Builds → Builder before removing it."
                    .into(),
            );
        }
        let instance = metadata(&root.join("instances").join(name)).await?;
        let (args, message) = if action == BuilderAction::Create {
            if instance.is_some() {
                return Err("A builder with this name already exists.".into());
            }
            (
                vec![
                    "create",
                    "--name",
                    name,
                    "--driver",
                    "docker-container",
                    "--",
                    &self.host,
                ],
                format!(
                    "Created {name}. Use docker buildx build --builder {name} to start a build.",
                ),
            )
        } else {
            check_node(&instance.ok_or("Builder not found.")?, name, &self.host)?;
            if action == BuilderAction::Stop {
                (vec!["stop", "--", name], format!("Stopped {name}."))
            } else {
                if selected.is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(name)) {
                    return Err(
                        "BUILDX_BUILDER selects this builder. Choose another before removal."
                            .into(),
                    );
                }
                ensure_unselected(root, name).await?;
                (
                    vec!["rm", "--keep-state", "--", name],
                    format!("Removed {name}. BuildKit state retained."),
                )
            }
        };
        // Explicit positional names override ambient selection. Never use --use,
        // --append or --node, which could switch or edit an existing builder.
        let line = CommandLine {
            program: self.program.clone(),
            host: self.host.clone(),
            args: args.into_iter().map(Into::into).collect(),
        };
        self.execute(&line, false).await?;
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::compose::{ProcessEvent, ProcessStream};
    use std::{cell::RefCell, io};
    use wisp_core::Paths;

    const HOST: &str = "npipe:////./pipe/wisp-test-builds";
    const GROUP: &str = r#"{"Name":"wisp-dev","Driver":"docker-container","Nodes":[{"Name":"wisp-dev0","Endpoint":"npipe:////./pipe/wisp-test-builds"}]}"#;

    #[derive(Default)]
    struct Runner(RefCell<Vec<String>>);

    impl ProcessRunner for Runner {
        fn spawn(&self, line: &CommandLine) -> io::Result<ProcessStream> {
            assert_eq!(line.host, HOST);
            self.0.borrow_mut().push(
                line.args
                    .iter()
                    .map(|arg| arg.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            Ok(Box::pin(futures_util::stream::iter([
                ProcessEvent::Exited(Ok(0)),
            ])))
        }
    }

    fn client(root: &Path) -> Buildx<Runner> {
        Buildx::new(
            &Paths::under(root.into(), root.into()),
            "wisp-test-builds",
            Runner::default(),
        )
    }

    #[tokio::test]
    async fn uses_explicit_pipe_and_retains_buildkit_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bx = client(root);
        bx.manage_at(root, BuilderAction::Create, "wisp-dev", None)
            .await
            .unwrap();
        fs::create_dir(root.join("instances")).await.unwrap();
        fs::write(root.join("instances/wisp-dev"), GROUP)
            .await
            .unwrap();
        assert!(
            bx.manage_at(root, BuilderAction::Create, "wisp-dev", None)
                .await
                .is_err(),
        );
        bx.manage_at(root, BuilderAction::Stop, "wisp-dev", None)
            .await
            .unwrap();
        bx.manage_at(root, BuilderAction::Remove, "wisp-dev", None)
            .await
            .unwrap();
        assert_eq!(
            *bx.runner.0.borrow(),
            [
                "create --name wisp-dev --driver docker-container -- npipe:////./pipe/wisp-test-builds",
                "stop -- wisp-dev",
                "rm --keep-state -- wisp-dev",
            ],
        );
    }

    #[tokio::test]
    async fn removing_the_wisp_selection_requires_an_explicit_builder_switch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("instances")).await.unwrap();
        fs::write(root.join("instances/wisp-dev"), GROUP)
            .await
            .unwrap();
        let mut bx = client(root);
        for selected in ["wisp-dev", "WISP-DEV"] {
            bx.select(selected).unwrap();
            let refusal = bx
                .manage_at(root, BuilderAction::Remove, "wisp-dev", None)
                .await;
            assert!(refusal.unwrap_err().contains("selected in Wisp"));
            assert_eq!(bx.builder, selected);
            assert!(bx.runner.0.borrow().is_empty());
        }
        bx.select("default").unwrap();
        bx.manage_at(root, BuilderAction::Remove, "wisp-dev", None)
            .await
            .unwrap();
        assert_eq!(*bx.runner.0.borrow(), ["rm --keep-state -- wisp-dev"]);
    }

    #[tokio::test]
    async fn wrong_endpoint_selection_or_invalid_name_never_spawns_buildx() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bx = client(root);
        for bad in ["default", "--help", "wisp-", "wisp-../other", "wisp-a b"] {
            assert!(
                bx.manage_at(root, BuilderAction::Create, bad, None)
                    .await
                    .is_err(),
            );
        }
        fs::create_dir(root.join("instances")).await.unwrap();
        let path = root.join("instances/wisp-dev");
        for bad in [
            GROUP.replace(HOST, "tcp://example.invalid:2376"),
            GROUP.replace("docker-container", "remote"),
            GROUP.replace("wisp-dev0", "other"),
            GROUP.replace("wisp-dev", "wisp-other"),
            GROUP.replace("]}", ",{}]}"),
            "bad json".into(),
        ] {
            fs::write(&path, bad).await.unwrap();
            assert!(
                bx.manage_at(root, BuilderAction::Stop, "wisp-dev", None)
                    .await
                    .is_err(),
            );
            assert!(
                bx.manage_at(root, BuilderAction::Remove, "wisp-dev", None)
                    .await
                    .is_err(),
            );
        }
        fs::write(path, GROUP).await.unwrap();
        let result = bx
            .manage_at(
                root,
                BuilderAction::Remove,
                "wisp-dev",
                Some("wisp-dev".as_ref()),
            )
            .await;
        assert!(result.unwrap_err().contains("BUILDX_BUILDER"));
        fs::write(root.join("current"), r#"{"Name":"wisp-dev"}"#)
            .await
            .unwrap();
        assert!(
            bx.manage_at(root, BuilderAction::Remove, "wisp-dev", None)
                .await
                .is_err(),
        );
        fs::write(root.join("current"), r#"{"Name":"default"}"#)
            .await
            .unwrap();
        fs::create_dir(root.join("defaults")).await.unwrap();
        fs::write(root.join("defaults/key"), "wisp-dev")
            .await
            .unwrap();
        assert!(
            bx.manage_at(root, BuilderAction::Remove, "wisp-dev", None)
                .await
                .is_err(),
        );
        assert!(bx.runner.0.borrow().is_empty());
    }

    #[tokio::test]
    async fn missing_buildx_and_cancelled_requests_do_not_report_success() {
        use std::{cell::Cell, rc::Rc};
        struct Pending(Rc<Cell<bool>>);
        impl ProcessRunner for Pending {
            fn spawn(&self, _: &CommandLine) -> io::Result<ProcessStream> {
                let alive = self.0.clone();
                alive.set(true);
                struct Child(Rc<Cell<bool>>);
                impl Drop for Child {
                    fn drop(&mut self) {
                        self.0.set(false);
                    }
                }
                let child = Child(alive);
                Ok(Box::pin(futures_util::stream::poll_fn(move |_| {
                    let _keep_alive = &child;
                    std::task::Poll::Pending
                })))
            }
        }
        struct Missing;
        impl ProcessRunner for Missing {
            fn spawn(&self, _: &CommandLine) -> io::Result<ProcessStream> {
                Err(ErrorKind::NotFound.into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let paths = Paths::under(root.into(), root.into());
        let missing = Buildx::new(&paths, "wisp-test-builds", Missing);
        let result = missing
            .manage_at(root, BuilderAction::Create, "wisp-dev", None)
            .await;
        assert!(result.unwrap_err().contains("Cannot start bundled Buildx"));
        let alive = Rc::new(Cell::new(false));
        let bx = Buildx::new(&paths, "wisp-test-builds", Pending(alive.clone()));
        let task = bx.manage_at(root, BuilderAction::Create, "wisp-dev", None);
        let mut task = Box::pin(task);
        tokio::select! {
            result = &mut task => panic!("unexpected completion {result:?}"),
            _ = async { while !alive.get() { tokio::task::yield_now().await; } } => {}
        }
        drop(task);
        assert!(!alive.get());
    }
}
