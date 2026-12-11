use std::path::PathBuf;

use wisp_core::{EngineState, ErrorCode};
use wisp_engine::context::WISP_ENGINE_HOST;
use wisp_platform::{
    probe::PipeState,
    wsl::{VersionReport, WslError, WslInfo, WslVersion},
};

use super::{
    checks::{CheckId, Status, evaluate, is_docker_desktop_cli},
    facts::{
        DaemonFacts, DistroFacts, DockerCliFacts, DockerConfigFacts, DockerDesktopFacts, Facts,
        PingFacts, PipeFacts, Problem, Registration,
    },
    *,
};
use crate::{
    context::{ContextReport, Source},
    docker_api::Ping,
};

const DD_BIN: &str = r"C:\Program Files\Docker\Docker\resources\bin";
const WISP_BIN: &str = r"C:\Users\me\AppData\Local\Wisp\bin";

/// A machine where everything is set up for Wisp and Docker Desktop is absent.
fn healthy() -> Facts {
    Facts {
        wsl: Ok(WslInfo {
            version: VersionReport {
                wsl: WslVersion::parse("3.0.5.0").unwrap(),
                kernel: Some("6.18.58.1-1".to_owned()),
                windows: None,
            },
            default_version: Some(2),
            virtualization: Some(true),
        }),
        default_distro: Ok(Some("Ubuntu".to_owned())),
        distro: DistroFacts {
            name: "wisp".to_owned(),
            registration: Ok(Registration::Managed {
                base_path: PathBuf::from(r"C:\Users\me\AppData\Local\Wisp\distro"),
            }),
        },
        config: Ok(Vec::new()),
        config_path: PathBuf::from(r"C:\Users\me\AppData\Roaming\Wisp\config.toml"),
        daemon: DaemonFacts::Running {
            version: "0.1.0".to_owned(),
            protocol_version: "1.0".to_owned(),
            state: Ok(EngineState::Running),
            lazy_start: Some(true),
        },
        engine_pipe: PipeFacts {
            name: "wisp_engine".to_owned(),
            state: Ok(PipeState::Served { pid: 42 }),
            server: Some("wispd.exe".to_owned()),
        },
        ping: PingFacts::Answered(Ping {
            api_version: Some("1.52".to_owned()),
            os_type: Some("linux".to_owned()),
        }),
        context: Ok(ContextReport {
            name: "wisp".to_owned(),
            source: Source::ConfigFile,
            host: Some(WISP_ENGINE_HOST.to_owned()),
            is_wisp: true,
            wisp_context_host: Some(WISP_ENGINE_HOST.to_owned()),
            config_dir: PathBuf::from(r"C:\Users\me\.docker"),
        }),
        docker_config: Ok(DockerConfigFacts {
            path: PathBuf::from(r"C:\Users\me\.docker\config.json"),
            creds_store: Some("wincred".to_owned()),
        }),
        default_pipe: PipeFacts {
            name: "docker_engine".to_owned(),
            state: Ok(PipeState::Absent),
            server: None,
        },
        docker_cli: DockerCliFacts {
            on_path: vec![PathBuf::from(WISP_BIN).join("docker.exe")],
            desktop_helper_on_path: false,
            wisp_dirs: vec![PathBuf::from(WISP_BIN)],
        },
        docker_desktop: DockerDesktopFacts {
            installed: None,
            running: Vec::new(),
        },
    }
}

/// The owner's machine: Docker Desktop installed side by side and running (#12).
fn with_docker_desktop_running() -> Facts {
    Facts {
        default_distro: Ok(Some("docker-desktop-data".to_owned())),
        context: Ok(ContextReport {
            name: "default".to_owned(),
            source: Source::ConfigFile,
            host: Some("npipe:////./pipe/docker_engine".to_owned()),
            is_wisp: false,
            wisp_context_host: None,
            config_dir: PathBuf::from(r"C:\Users\me\.docker"),
        }),
        docker_config: Ok(DockerConfigFacts {
            path: PathBuf::from(r"C:\Users\me\.docker\config.json"),
            creds_store: Some("desktop".to_owned()),
        }),
        default_pipe: PipeFacts {
            name: "docker_engine".to_owned(),
            state: Ok(PipeState::Served { pid: 7 }),
            server: Some("com.docker.backend.exe".to_owned()),
        },
        docker_cli: DockerCliFacts {
            on_path: vec![PathBuf::from(DD_BIN).join("docker.exe")],
            desktop_helper_on_path: true,
            wisp_dirs: vec![PathBuf::from(WISP_BIN)],
        },
        docker_desktop: DockerDesktopFacts {
            installed: Some(PathBuf::from(r"C:\Program Files\Docker\Docker")),
            running: vec![
                "Docker Desktop.exe".to_owned(),
                "com.docker.backend.exe".to_owned(),
            ],
        },
        ..healthy()
    }
}

fn status_of(facts: &Facts, id: CheckId) -> Status {
    find(facts, id).status
}

fn find(facts: &Facts, id: CheckId) -> Check {
    evaluate(facts)
        .into_iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no check {id:?}"))
}

#[test]
fn a_healthy_machine_passes_every_check() {
    let report = Report::new(evaluate(&healthy()));
    let failing: Vec<_> = report
        .checks
        .iter()
        .filter(|c| c.status != Status::Ok)
        .collect();
    assert!(failing.is_empty(), "{failing:#?}");
    assert_eq!(report.exit_code(), 0);
    assert_eq!(report.counts.ok, report.checks.len());
}

#[test]
fn docker_desktop_side_by_side_gives_warnings_with_hints() {
    let facts = with_docker_desktop_running();
    let report = Report::new(evaluate(&facts));
    let warned: Vec<CheckId> = report
        .checks
        .iter()
        .filter(|c| c.status == Status::Warn)
        .map(|c| c.id)
        .collect();
    assert_eq!(
        warned,
        [
            CheckId::WslDefaultDistro,
            CheckId::DockerContext,
            CheckId::DefaultPipe,
            CheckId::DockerCli,
            CheckId::CredsStore,
            CheckId::DockerDesktop,
        ],
    );
    assert!(report.checks.iter().all(|c| c.status != Status::Error));
    assert!(
        report
            .checks
            .iter()
            .filter(|c| c.status == Status::Warn)
            .all(|c| c.hint.is_some()),
    );
    assert_eq!(report.exit_code(), 2);
    let context = find(&facts, CheckId::DockerContext);
    assert_eq!(
        context.summary,
        "docker uses `default` (from config.json), not `wisp`",
    );
    assert!(context.hint.unwrap().contains("wisp context use"));
    assert!(
        find(&facts, CheckId::DefaultPipe)
            .summary
            .contains("com.docker.backend.exe (pid 7)"),
    );
    assert!(
        find(&facts, CheckId::CredsStore)
            .hint
            .unwrap()
            .contains("\"credsStore\": \"wincred\""),
    );
}

#[test]
fn docker_desktop_installed_but_stopped_is_fine() {
    let facts = Facts {
        default_pipe: healthy().default_pipe,
        docker_desktop: DockerDesktopFacts {
            installed: Some(PathBuf::from(r"C:\Program Files\Docker\Docker")),
            running: Vec::new(),
        },
        ..with_docker_desktop_running()
    };
    assert_eq!(status_of(&facts, CheckId::DockerDesktop), Status::Ok);
    assert_eq!(status_of(&facts, CheckId::DefaultPipe), Status::Ok);
}

#[test]
fn a_desktop_creds_store_without_its_helper_is_an_error() {
    let mut facts = with_docker_desktop_running();
    facts.docker_cli.desktop_helper_on_path = false;
    assert_eq!(status_of(&facts, CheckId::CredsStore), Status::Error);
    facts.docker_config = Ok(DockerConfigFacts {
        path: PathBuf::from("config.json"),
        creds_store: None,
    });
    assert_eq!(status_of(&facts, CheckId::CredsStore), Status::Ok);
}

#[test]
fn missing_wsl_is_an_error_with_the_install_hint() {
    let facts = Facts {
        wsl: Err(Problem::from(&WslError::NotInstalled)),
        ..healthy()
    };
    let check = find(&facts, CheckId::Wsl);
    assert_eq!(check.status, Status::Error);
    assert!(check.hint.unwrap().contains("wsl --install"));
    assert_eq!(status_of(&facts, CheckId::Virtualization), Status::Skipped);
    assert_eq!(Report::new(evaluate(&facts)).exit_code(), 1);
}

#[test]
fn wsl_problems_map_to_their_checks() {
    let mut facts = healthy();
    let Ok(info) = &mut facts.wsl else {
        unreachable!()
    };
    info.version.wsl = WslVersion::parse("1.2.5.0").unwrap();
    info.default_version = Some(1);
    info.virtualization = Some(false);
    assert_eq!(status_of(&facts, CheckId::Wsl), Status::Error);
    assert_eq!(status_of(&facts, CheckId::WslDefaultVersion), Status::Warn);
    let virtualization = find(&facts, CheckId::Virtualization);
    assert_eq!(virtualization.status, Status::Error);
    assert!(virtualization.hint.unwrap().contains("BIOS"));
}

#[test]
fn a_foreign_distro_named_wisp_is_an_error() {
    let foreign = WslError::NotManaged {
        distro: wisp_platform::wsl::DistroName::default(),
        found: Some(PathBuf::from(r"D:\elsewhere")),
        expected: PathBuf::from(r"C:\wisp\distro"),
    };
    let facts = Facts {
        distro: DistroFacts {
            name: "wisp".to_owned(),
            registration: Ok(Registration::Foreign {
                problem: Problem::from(&foreign),
            }),
        },
        ..healthy()
    };
    let check = find(&facts, CheckId::Distro);
    assert_eq!(check.status, Status::Error);
    assert!(check.summary.contains(r"D:\elsewhere"), "{}", check.summary);
    let fresh = Facts {
        distro: DistroFacts {
            name: "wisp".to_owned(),
            registration: Ok(Registration::NotRegistered),
        },
        ..healthy()
    };
    assert_eq!(status_of(&fresh, CheckId::Distro), Status::Ok);
}

#[test]
fn without_wispd_the_engine_checks_are_skipped() {
    let facts = Facts {
        daemon: DaemonFacts::NotRunning,
        engine_pipe: PipeFacts {
            state: Ok(PipeState::Absent),
            server: None,
            ..healthy().engine_pipe
        },
        ping: PingFacts::Skipped("wispd is not running".to_owned()),
        ..healthy()
    };
    assert_eq!(status_of(&facts, CheckId::Daemon), Status::Warn);
    for id in [CheckId::Engine, CheckId::EnginePipe, CheckId::EnginePing] {
        assert_eq!(status_of(&facts, id), Status::Skipped, "{id:?}");
    }
}

#[test]
fn a_squatted_or_missing_engine_pipe_is_an_error() {
    let squatted = Facts {
        engine_pipe: PipeFacts {
            state: Ok(PipeState::Served { pid: 9 }),
            server: Some("evil.exe".to_owned()),
            ..healthy().engine_pipe
        },
        ..healthy()
    };
    let check = find(&squatted, CheckId::EnginePipe);
    assert_eq!(check.status, Status::Error);
    assert!(check.summary.contains("evil.exe (pid 9), not by wispd"));
    let missing = Facts {
        engine_pipe: PipeFacts {
            state: Ok(PipeState::Absent),
            server: None,
            ..healthy().engine_pipe
        },
        ..healthy()
    };
    assert_eq!(status_of(&missing, CheckId::EnginePipe), Status::Error);
}

#[test]
fn engine_states_are_judged() {
    let with_state = |state| Facts {
        daemon: DaemonFacts::Running {
            version: "0.1.0".to_owned(),
            protocol_version: "1.0".to_owned(),
            state: Ok(state),
            lazy_start: Some(true),
        },
        ..healthy()
    };
    let stopped = find(&with_state(EngineState::Stopped), CheckId::Engine);
    assert_eq!(stopped.status, Status::Ok);
    assert!(stopped.summary.contains("first docker command"));
    let failed = with_state(EngineState::Failed {
        code: ErrorCode::EngineStartTimeout,
        message: "dockerd did not answer".to_owned(),
    });
    assert_eq!(status_of(&failed, CheckId::Engine), Status::Error);
    let ping_failed = Facts {
        ping: PingFacts::Failed("HTTP 502".to_owned()),
        ..healthy()
    };
    assert_eq!(status_of(&ping_failed, CheckId::EnginePing), Status::Error);
}

#[test]
fn environment_overrides_of_the_context_are_warned_about() {
    let facts = Facts {
        context: Ok(ContextReport {
            name: "default".to_owned(),
            source: Source::DockerHostEnv,
            host: Some("tcp://localhost:2375".to_owned()),
            is_wisp: false,
            wisp_context_host: Some(WISP_ENGINE_HOST.to_owned()),
            config_dir: PathBuf::from("."),
        }),
        ..healthy()
    };
    let check = find(&facts, CheckId::DockerContext);
    assert_eq!(check.status, Status::Warn);
    assert!(check.hint.unwrap().contains("DOCKER_HOST"));
}

#[test]
fn config_problems_are_reported() {
    let unknown = Facts {
        config: Ok(vec!["engine.idle_timeut".to_owned()]),
        ..healthy()
    };
    assert_eq!(status_of(&unknown, CheckId::Config), Status::Warn);
    let invalid = Facts {
        config: Err(Problem::new(
            ErrorCode::ConfigInvalid,
            "memory_max too small",
        )),
        ..healthy()
    };
    assert_eq!(status_of(&invalid, CheckId::Config), Status::Error);
}

#[test]
fn docker_desktop_cli_dirs_are_recognized() {
    assert!(is_docker_desktop_cli(
        &PathBuf::from(DD_BIN).join("docker.exe")
    ));
    assert!(is_docker_desktop_cli(&PathBuf::from(
        r"c:\users\me\appdata\local\programs\docker\docker\resources\bin\docker.exe",
    )));
    assert!(!is_docker_desktop_cli(
        &PathBuf::from(WISP_BIN).join("docker.exe")
    ));
}

#[test]
fn human_output_lists_findings_and_hints() {
    let report = Report::new(evaluate(&with_docker_desktop_running()));
    let text = render(&report, Painter::plain());
    assert!(
        text.contains("warn  Docker Desktop       Docker Desktop is running (Docker Desktop.exe, com.docker.backend.exe)"),
        "{text}",
    );
    assert!(text.contains("-> Both engines use memory."), "{text}");
    assert!(text.ends_with("\n6 warnings.\n"), "{text}");
    assert!(!text.contains('\u{1b}'));
}

#[test]
fn json_output_is_stable() {
    let report = Report::new(evaluate(&with_docker_desktop_running()));
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["status"], "warn");
    assert_eq!(json["counts"]["warn"], 6);
    let check = &json["checks"][0];
    assert_eq!(check["id"], "wsl");
    assert_eq!(check["title"], "WSL");
    assert_eq!(check["status"], "ok");
    assert_eq!(check["hint"], serde_json::Value::Null);
    let ids: Vec<&str> = json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "wsl",
            "wsl_default_version",
            "virtualization",
            "wsl_default_distro",
            "distro",
            "config",
            "daemon",
            "engine",
            "engine_pipe",
            "engine_ping",
            "docker_context",
            "default_pipe",
            "docker_cli",
            "creds_store",
            "docker_desktop",
        ],
    );
}
