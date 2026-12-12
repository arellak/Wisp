use std::{fs, path::PathBuf, sync::Mutex};

use wisp_core::Paths;
use wisp_engine::context::{
    CONFIG_FILE, ContextCleanup, CurrentChange, EnvOverrides, PLUGIN_RECORD_FILE, PluginCleanup,
    SaveOutcome, WISP_CONTEXT, WispContextState, ensure_wisp_context, meta_path, record_installed,
    use_context, user_plugin_dir,
};
use wisp_ipc::{DEFAULT_DOCKER_PIPE, Endpoint};
use wisp_platform::{
    autostart::{Autostart, MemoryRunKey, RunValueName},
    registry::RegText,
    user_path::{MemoryPathKey, PathRemoval},
    wsl::DistroName,
};

use super::{
    data::DataRemoval,
    host::{SystemHost, clear_start_at_login, remove_login_entry},
    render::{self, Plan},
    steps::{
        AutostartRemoval, DaemonStop, DistroRemoval, EngineStop, Host, Options, Outcome,
        PluginRemoval, Skip, uninstall,
    },
    *,
};
use crate::{autostart::DAEMON_EXE, context::PLUGIN_DIR, output::Painter, session::Session};

#[derive(Default)]
struct FakeHost {
    calls: Mutex<Vec<&'static str>>,
    daemon_fails: bool,
    context_fails: bool,
    distro: Option<DistroRemoval>,
}

impl FakeHost {
    fn call(&self, name: &'static str) {
        self.calls.lock().unwrap().push(name);
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

impl Host for FakeHost {
    async fn stop_daemon(&self) -> anyhow::Result<DaemonStop> {
        self.call("daemon");
        if self.daemon_fails {
            anyhow::bail!("wispd did not exit");
        }
        Ok(DaemonStop::Stopped)
    }

    async fn stop_engine(&self) -> anyhow::Result<EngineStop> {
        self.call("engine");
        Ok(EngineStop::Stopped)
    }

    fn remove_autostart(&self) -> anyhow::Result<AutostartRemoval> {
        self.call("autostart");
        Ok(AutostartRemoval::Removed)
    }

    fn remove_path_entry(&self) -> anyhow::Result<PathRemoval> {
        self.call("path");
        Ok(PathRemoval::Unchanged)
    }

    fn remove_context(&self) -> anyhow::Result<ContextCleanup> {
        self.call("context");
        if self.context_fails {
            anyhow::bail!("config.json is not valid JSON");
        }
        Ok(ContextCleanup {
            context: WispContextState::Removed,
            current: CurrentChange::Default,
            saved: SaveOutcome::Unchanged,
        })
    }

    fn remove_plugins(&self) -> anyhow::Result<PluginRemoval> {
        self.call("plugins");
        Ok(PluginRemoval {
            extra_dir: true,
            copies: PluginCleanup::default(),
        })
    }

    async fn remove_distro(&self) -> anyhow::Result<DistroRemoval> {
        self.call("distro");
        self.distro
            .clone()
            .ok_or_else(|| anyhow::anyhow!("wsl.exe --unregister failed"))
    }

    fn remove_data(&self) -> anyhow::Result<DataRemoval> {
        self.call("data");
        Ok(DataRemoval::default())
    }
}

const ALL_STEPS: [&str; 8] = [
    "daemon",
    "engine",
    "autostart",
    "path",
    "context",
    "plugins",
    "distro",
    "data",
];

fn fake(distro: Option<DistroRemoval>) -> FakeHost {
    FakeHost {
        distro,
        ..FakeHost::default()
    }
}

#[tokio::test]
async fn a_full_uninstall_runs_every_step_in_order() {
    let host = fake(Some(DistroRemoval::Unregistered));
    let report = uninstall(&host, Options { keep_data: false }).await;
    assert_eq!(host.calls(), ALL_STEPS);
    assert!(report.succeeded());
    assert!(matches!(report.data, Outcome::Done(_)));
}

#[tokio::test]
async fn keeping_data_never_touches_the_distro_or_the_data() {
    let host = fake(Some(DistroRemoval::Unregistered));
    let report = uninstall(&host, Options { keep_data: true }).await;
    assert_eq!(host.calls(), &ALL_STEPS[..6]);
    assert!(matches!(report.distro, Outcome::Skipped(Skip::KeepData)));
    assert!(matches!(report.data, Outcome::Skipped(Skip::KeepData)));
    assert!(report.succeeded());
}

#[tokio::test]
async fn a_running_wispd_keeps_the_engine_and_its_data() {
    let host = FakeHost {
        daemon_fails: true,
        ..fake(Some(DistroRemoval::Unregistered))
    };
    let report = uninstall(&host, Options { keep_data: false }).await;
    assert_eq!(
        host.calls(),
        ["daemon", "autostart", "path", "context", "plugins"],
    );
    assert!(matches!(
        report.engine,
        Outcome::Skipped(Skip::DaemonRunning),
    ));
    assert!(matches!(report.data, Outcome::Skipped(Skip::DaemonRunning)));
    assert!(!report.succeeded());
}

#[tokio::test]
async fn a_foreign_distro_keeps_the_data() {
    let host = fake(Some(DistroRemoval::Foreign {
        found: PathBuf::from(r"D:\elsewhere"),
    }));
    let report = uninstall(&host, Options { keep_data: false }).await;
    assert_eq!(host.calls(), &ALL_STEPS[..7]);
    assert!(matches!(report.data, Outcome::Skipped(Skip::ForeignDistro)));
}

#[tokio::test]
async fn a_failed_unregister_keeps_the_data() {
    let host = fake(None);
    let report = uninstall(&host, Options { keep_data: false }).await;
    assert_eq!(host.calls(), &ALL_STEPS[..7]);
    assert!(report.distro.failed());
    assert!(matches!(report.data, Outcome::Skipped(Skip::DistroFailed)));
    assert!(!report.succeeded());
}

#[tokio::test]
async fn one_failing_step_does_not_stop_the_others() {
    let host = FakeHost {
        context_fails: true,
        ..fake(Some(DistroRemoval::Unregistered))
    };
    let report = uninstall(&host, Options { keep_data: false }).await;
    assert_eq!(host.calls(), ALL_STEPS);
    assert!(report.context.failed());
    assert!(!report.succeeded());
    let text = render::report(&report, &plan(false), Painter::plain());
    assert!(
        text.contains("error: removing the docker context: config.json is not valid JSON"),
        "{text}",
    );
    assert!(text.contains("run `wisp uninstall` again"), "{text}");
}

#[test]
fn only_the_exact_phrase_confirms() {
    assert!(confirmed("UNINSTALL WISP\r\n"));
    for answer in ["", "y", "yes", "uninstall wisp", "UNINSTALL"] {
        assert!(!confirmed(answer), "{answer:?}");
    }
}

fn plan(keep_data: bool) -> Plan {
    Plan {
        distro: "wisp".to_owned(),
        bin_dir: PathBuf::from(r"C:\Users\me\AppData\Local\Wisp\bin"),
        data_dir: PathBuf::from(r"C:\Users\me\AppData\Local\Wisp"),
        config_dir: PathBuf::from(r"C:\Users\me\AppData\Roaming\Wisp"),
        docker_config: PathBuf::from(r"C:\Users\me\.docker"),
        keep_data,
    }
}

#[test]
fn the_plan_names_the_data_it_deletes() {
    let text = render::plan(&plan(false), Painter::plain());
    assert!(
        text.contains("the WSL distro `wisp` with every image, container and volume in it"),
        "{text}",
    );
    assert!(text.contains("--keep-data"), "{text}");
    assert!(text.contains("Docker Desktop, its contexts and other WSL distros are not touched"));
    let kept = render::plan(&plan(true), Painter::plain());
    assert!(kept.contains("It keeps the WSL distro `wisp`"), "{kept}");
    assert!(!kept.contains("every image"), "{kept}");
}

struct Machine {
    _root: tempfile::TempDir,
    host: SystemHost<MemoryRunKey, MemoryPathKey>,
}

impl Machine {
    /// An MSI-shaped install under a temp directory, with docker switched to `wisp` from
    /// `desktop-linux`, the login entry on, Wisp first in the user PATH and one plugin copy.
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("Local").join("Wisp");
        let paths = Paths {
            config_dir: root.path().join("Roaming").join("Wisp"),
            resources_dir: data.join("bin"),
            data_dir: data,
        };
        let plugins = paths.resources_dir.join(PLUGIN_DIR);
        fs::create_dir_all(&plugins).unwrap();
        fs::write(paths.resources_dir.join(DAEMON_EXE), b"wispd").unwrap();
        fs::write(plugins.join("docker-compose.exe"), b"compose").unwrap();
        fs::create_dir_all(paths.logs_dir()).unwrap();
        fs::write(paths.logs_dir().join("wispd.log"), b"log").unwrap();
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(paths.config_file(), "[general]\nstart_at_login = true\n").unwrap();

        let docker = root.path().join(".docker");
        let desktop = meta_path(&docker, "desktop-linux");
        fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        fs::write(
            &desktop,
            r#"{"Name":"desktop-linux","Metadata":{},"Endpoints":{"docker":{"Host":"npipe:////./pipe/dockerDesktopLinuxEngine","SkipTLSVerify":false}}}"#,
        )
        .unwrap();
        let extra = serde_json::json!({
            "currentContext": "desktop-linux",
            "cliPluginsExtraDirs": [&plugins],
        });
        fs::write(docker.join(CONFIG_FILE), extra.to_string()).unwrap();
        ensure_wisp_context(&docker).unwrap();
        use_context(&docker, WISP_CONTEXT, &EnvOverrides::default()).unwrap();
        let copy = user_plugin_dir(&docker).join("docker-buildx.exe");
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::write(&copy, b"buildx").unwrap();
        record_installed(
            &paths.state_dir().join(PLUGIN_RECORD_FILE),
            std::slice::from_ref(&copy),
        )
        .unwrap();

        let run_value = RunValueName::new("WispTest-uninstall").unwrap();
        let run_key = MemoryRunKey::with_command(
            run_value.as_str(),
            &format!(
                "\"{}\" --background",
                paths.resources_dir.join(DAEMON_EXE).display(),
            ),
        );
        let path_key = MemoryPathKey::with_value(RegText::Expandable(format!(
            r"{};%USERPROFILE%\bin",
            paths.bin_dir().display(),
        )));
        let pid = std::process::id();
        let session = Session {
            endpoint: Endpoint::named(&format!("wisp-test-uninstall-{pid}")).unwrap(),
            endpoint_name: None,
            docker_pipe: DEFAULT_DOCKER_PIPE.to_owned(),
            distro: DistroName::new(&format!("wisp-test-uninstall-{pid}")).unwrap(),
            paths: paths.clone(),
        };
        let host = SystemHost {
            session,
            run_key,
            run_value,
            path_key,
            docker_config: docker,
            install_dir: paths.distro_dir(),
        };
        Self { _root: root, host }
    }

    fn paths(&self) -> &Paths {
        self.host.paths()
    }

    fn docker_config(&self) -> String {
        fs::read_to_string(self.host.docker_config.join(CONFIG_FILE)).unwrap()
    }
}

#[tokio::test]
async fn the_real_steps_undo_everything_wisp_changed() {
    let machine = Machine::new();
    let host = &machine.host;
    let report = uninstall(host, Options { keep_data: false }).await;
    let text = render::report(&report, &plan(false), Painter::plain());
    assert!(report.succeeded(), "{text}");

    assert!(matches!(
        report.daemon,
        Outcome::Done(DaemonStop::NotRunning),
    ));
    assert!(matches!(
        report.engine,
        Outcome::Done(EngineStop::NotRegistered),
    ));
    assert!(matches!(
        report.distro,
        Outcome::Done(DistroRemoval::NotRegistered),
    ));
    assert_eq!(host.run_key.command_of("WispTest-uninstall"), None);
    assert_eq!(
        host.path_key.value(),
        Some(RegText::Expandable(r"%USERPROFILE%\bin".to_owned())),
    );
    let config = machine.docker_config();
    assert!(
        config.contains("\"currentContext\":\"desktop-linux\""),
        "{config}",
    );
    assert!(!config.contains("cliPluginsExtraDirs"), "{config}");
    assert!(!meta_path(&host.docker_config, WISP_CONTEXT).exists());
    assert!(meta_path(&host.docker_config, "desktop-linux").is_file());
    assert!(
        !user_plugin_dir(&host.docker_config)
            .join("docker-buildx.exe")
            .exists(),
    );
    assert!(!machine.paths().logs_dir().exists());
    assert!(!machine.paths().config_dir.exists());
    assert!(machine.paths().resources_dir.join(DAEMON_EXE).is_file());
    assert!(text.contains("docker uses `desktop-linux` again"), "{text}");
    assert!(text.contains("Wisp is uninstalled."), "{text}");
}

#[tokio::test]
async fn keeping_data_leaves_the_data_with_autostart_off() {
    let machine = Machine::new();
    let report = uninstall(&machine.host, Options { keep_data: true }).await;
    assert!(report.succeeded());
    assert!(machine.paths().logs_dir().join("wispd.log").is_file());
    let config = fs::read_to_string(machine.paths().config_file()).unwrap();
    assert!(config.contains("start_at_login = false"), "{config}");
    assert_eq!(machine.host.run_key.command_of("WispTest-uninstall"), None);
    assert!(!meta_path(&machine.host.docker_config, WISP_CONTEXT).exists());
    let text = render::report(&report, &plan(true), Painter::plain());
    assert!(text.contains("Kept the WSL distro `wisp`"), "{text}");
}

#[test]
fn a_login_entry_of_another_install_stays() {
    let dir = tempfile::tempdir().unwrap();
    let mine = dir.path().join("mine").join(DAEMON_EXE);
    let other = dir.path().join("other").join(DAEMON_EXE);
    for exe in [&mine, &other] {
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(exe, b"wispd").unwrap();
    }
    let key = MemoryRunKey::with_command("Wisp", &format!("\"{}\" --background", other.display()));
    let entry = Autostart::new(key.clone(), RunValueName::default(), mine.clone());
    assert_eq!(
        remove_login_entry(&entry).unwrap(),
        AutostartRemoval::OtherInstall { exe: other },
    );
    assert!(key.command_of("Wisp").is_some());

    let gone = MemoryRunKey::with_command(
        "Wisp",
        &format!(
            "\"{}\" --background",
            dir.path().join("removed").join(DAEMON_EXE).display(),
        ),
    );
    let entry = Autostart::new(gone.clone(), RunValueName::default(), mine.clone());
    assert_eq!(
        remove_login_entry(&entry).unwrap(),
        AutostartRemoval::Removed,
    );
    assert_eq!(gone.command_of("Wisp"), None);
    let entry = Autostart::new(gone, RunValueName::default(), mine);
    assert_eq!(
        remove_login_entry(&entry).unwrap(),
        AutostartRemoval::NotRegistered,
    );
}

#[test]
fn start_at_login_is_cleared_only_in_an_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    assert!(!clear_start_at_login(&path).unwrap());
    assert!(!path.exists());
    fs::write(&path, "[general]\nstart_at_login = true\n").unwrap();
    assert!(clear_start_at_login(&path).unwrap());
    assert!(!clear_start_at_login(&path).unwrap());
}
