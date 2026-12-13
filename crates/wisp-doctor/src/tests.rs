use std::path::PathBuf;

use wisp_core::{EngineState, ErrorCode};
use wisp_engine::context::WISP_ENGINE_HOST;
use wisp_platform::{
    probe::PipeState,
    wsl::{WslError, WslVersion},
};

use crate::{
    Check, Report,
    checks::{CheckId, Status, evaluate, is_docker_desktop_cli},
    context::{ContextReport, Source},
    facts::{
        DaemonFacts, DistroFacts, DockerConfigFacts, DockerDesktopFacts, Facts, PingFacts,
        PipeFacts, Problem, Registration,
    },
    fixtures::{DD_BIN, WISP_BIN, healthy, with_docker_desktop_running},
};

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
fn disk_reports_allocated_size_and_low_host_space_without_starting_the_engine() {
    let mut facts = healthy();
    facts.daemon = DaemonFacts::NotRunning;
    let report = facts.disk.as_mut().unwrap();
    report.host.as_mut().unwrap().free_bytes = 2 << 30;
    report.vhdx = Some(wisp_core::disk::VhdxUsage {
        path: "ext4.vhdx".into(),
        logical_bytes: 20 << 30,
        allocated_bytes: 3 << 30,
        sparse: true,
    });
    let check = find(&facts, CheckId::Disk);
    assert_eq!(check.status, Status::Warn);
    assert!(check.summary.contains("3GiB allocated, 2GiB free"));
    facts.disk = Err("drive offline".into());
    assert_eq!(status_of(&facts, CheckId::Disk), Status::Skipped);
}

#[test]
fn gateway_checks_settings_without_claiming_reachability_or_waking_the_engine() {
    let mut facts = healthy();
    facts.daemon = DaemonFacts::NotRunning;
    let id = CheckId::HostGateway;
    assert!(find(&facts, id).hint.unwrap().contains("firewall"));
    facts.wsl_settings.as_mut().unwrap().networking_mode = Some("mirrored".into());
    assert_eq!(status_of(&facts, id), Status::Warn);
    facts.wsl_settings.as_mut().unwrap().host_address_loopback = Some(true);
    assert_eq!(status_of(&facts, id), Status::Ok);
    facts.wsl_settings.as_mut().unwrap().networking_mode = Some("none".into());
    assert_eq!(status_of(&facts, id), Status::Warn);
    facts.inject_host_names = Some(false);
    assert_eq!(status_of(&facts, id), Status::Skipped);
    facts.inject_host_names = Some(true);
    facts.wsl_settings = Err("unavailable".into());
    assert_eq!(status_of(&facts, id), Status::Skipped);
}

#[test]
fn gateway_overrides_are_visible_without_disclosing_the_address() {
    let mut facts = healthy();
    let id = CheckId::HostGateway;
    assert!(!find(&facts, id).summary.contains("manual"));
    for setting in [
        r#"host-gateway-ip = "192.0.2.10""#,
        r#"host-gateway-ips = ["192.0.2.10"]"#,
    ] {
        let config: wisp_core::Config =
            toml::from_str(&format!("[docker.daemon]\n{setting}")).unwrap();
        facts.gateway_override = config.docker.daemon.has_host_gateway();
        facts.wsl_settings.as_mut().unwrap().networking_mode = Some("nat".into());
        let check = find(&facts, id);
        assert!(check.summary.contains("manual Docker host gateway"));
        assert!(!format!("{check:?}").contains("192.0.2.10"));
        facts.wsl_settings.as_mut().unwrap().networking_mode = Some("mirrored".into());
        let check = find(&facts, id);
        assert_eq!(check.status, Status::Warn);
        assert!(check.summary.contains("hostAddressLoopback"));
        assert!(check.hint.unwrap().contains("host-gateway-ips"));
        facts.inject_host_names = Some(false);
        assert_eq!(status_of(&facts, id), Status::Skipped);
        assert!(!find(&facts, id).summary.contains("manual"));
        facts.inject_host_names = Some(true);
    }
}

#[test]
fn firewall_distinguishes_block_all_from_the_normal_inbound_default() {
    use wisp_platform::firewall::{FirewallProfile, InboundPolicy};

    let mut facts = healthy();
    let id = CheckId::WindowsFirewall;
    let check = find(&facts, id);
    assert_eq!(check.status, Status::Ok);
    assert!(check.summary.contains("Private: blocks inbound by default"));
    facts.firewall.as_mut().unwrap().push(FirewallProfile {
        name: "Public",
        inbound: InboundPolicy::BlockAll,
    });
    let check = find(&facts, id);
    assert_eq!(check.status, Status::Warn);
    assert!(check.summary.contains("Private: blocks inbound by default"));
    assert!(check.summary.contains("Public: blocks all inbound"));
    assert!(check.hint.unwrap().contains("WSL interface"));
    assert_eq!(status_of(&facts, CheckId::PublishedPorts), Status::Ok);
}

#[test]
fn firewall_reports_only_known_policy_even_with_the_engine_stopped() {
    use wisp_platform::firewall::{FirewallProfile, InboundPolicy};

    let mut facts = healthy();
    facts.daemon = DaemonFacts::NotRunning;
    facts.inject_host_names = Some(false);
    let id = CheckId::WindowsFirewall;
    facts.firewall = Some(vec![
        FirewallProfile {
            name: "Domain",
            inbound: InboundPolicy::Disabled,
        },
        FirewallProfile {
            name: "Public",
            inbound: InboundPolicy::AllowByDefault,
        },
    ]);
    let check = find(&facts, id);
    assert_eq!(check.status, Status::Ok);
    assert!(check.summary.contains("Domain: firewall disabled"));
    assert!(check.summary.contains("Public: allows inbound by default"));
    facts.firewall = Some(vec![]);
    assert_eq!(status_of(&facts, id), Status::Skipped);
    facts.firewall = None;
    assert_eq!(status_of(&facts, id), Status::Skipped);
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
        uses_desktop_helper: false,
    });
    assert_eq!(status_of(&facts, CheckId::CredsStore), Status::Ok);
}

#[test]
fn desktop_registry_overrides_are_reported_without_disclosing_accounts() {
    use wisp_engine::context::{CONFIG_FILE, switch_desktop_helper};

    for global in [None, Some("wincred"), Some("desktop")] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = serde_json::json!({
            "credHelpers": {"private.example.invalid": "desktop", "other.invalid": "custom"},
            "auths": {"private.example.invalid": {"auth": "synthetic-auth-marker"}}
        });
        if let Some(store) = global {
            config["credsStore"] = store.into();
        }
        let path = dir.path().join(CONFIG_FILE);
        let original = config.to_string();
        std::fs::write(&path, &original).unwrap();
        let mut facts = healthy();
        facts.docker_config = crate::gather::docker_config_at(dir.path());
        for (on_path, expected) in [(false, Status::Error), (true, Status::Warn)] {
            facts.docker_cli.desktop_helper_on_path = on_path;
            let check = find(&facts, CheckId::CredsStore);
            assert_eq!(check.status, expected);
            let hint = check.hint.unwrap();
            assert!(hint.contains("credHelpers"));
            assert_eq!(hint.contains("\"credsStore\""), global == Some("desktop"));
            let report = serde_json::to_string(&Report::new(evaluate(&facts))).unwrap();
            for marker in [
                "private.example.invalid",
                "other.invalid",
                "synthetic-auth-marker",
            ] {
                assert!(!report.contains(marker));
                assert!(!format!("{:?}", facts.docker_config).contains(marker));
            }
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        switch_desktop_helper(dir.path()).unwrap();
        facts.docker_config = crate::gather::docker_config_at(dir.path());
        facts.docker_cli.desktop_helper_on_path = false;
        assert_eq!(status_of(&facts, CheckId::CredsStore), Status::Ok);
        let updated: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(updated["auths"], config["auths"]);
        assert_eq!(updated["credHelpers"]["other.invalid"], "custom");
    }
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
fn doctor_explains_a_reset_after_selecting_wisp_and_preserves_the_profile() {
    use wisp_engine::context::{self, EnvOverrides, WISP_CONTEXT};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(context::CONFIG_FILE);
    let reset = r#"{"currentContext":"default","credsStore":"desktop"}"#;
    std::fs::write(&path, reset).unwrap();
    let env = EnvOverrides::default();
    let check = |env: &EnvOverrides| {
        let list = context::list_contexts(dir.path(), env).unwrap();
        let mut facts = healthy();
        facts.context = Ok(ContextReport::from_list(&list, dir.path().to_owned(), env));
        find(&facts, CheckId::DockerContext)
    };
    context::ensure_wisp_context(dir.path()).unwrap();
    assert!(!check(&env).summary.contains("changed"));
    context::use_context(dir.path(), WISP_CONTEXT, &env).unwrap();
    assert_eq!(check(&env).status, Status::Ok);
    std::fs::write(&path, reset).unwrap();
    let warning = check(&env);
    assert_eq!(warning.status, Status::Warn);
    assert!(warning.summary.contains("changed"));
    assert!(warning.summary.contains("`default`"));
    assert!(warning.hint.unwrap().contains("wisp context use wisp"));
    let overridden = check(&EnvOverrides {
        docker_context: Some("other".to_owned()),
        ..env
    });
    assert!(!overridden.summary.contains("changed"));
    assert!(overridden.hint.unwrap().contains("DOCKER_CONTEXT"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), reset);
}

#[test]
fn context_repair_hints_respect_the_owner_of_the_wisp_name() {
    use wisp_engine::context::{self, EnvOverrides, WISP_CONTEXT};

    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join(context::CONFIG_FILE);
    let selected = br#"{"currentContext":"wisp","other":true}"#;
    std::fs::write(&profile, selected).unwrap();
    let path = context::meta_path(dir.path(), WISP_CONTEXT);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let check = |env: &EnvOverrides| {
        let list = context::list_contexts(dir.path(), env).unwrap();
        let report = ContextReport::from_list(&list, dir.path().to_owned(), env);
        assert!(!report.is_wisp);
        let mut facts = healthy();
        facts.context = Ok(report);
        let warning = find(&facts, CheckId::DockerContext);
        assert_eq!(warning.status, Status::Warn);
        warning.hint.unwrap()
    };
    let env = EnvOverrides::default();
    assert!(check(&env).contains("wisp context use"));
    let foreign = br#"{"Name":"wisp","Endpoints":{"docker":{"Host":"npipe:////./pipe/other"}}}"#;
    std::fs::write(&path, foreign).unwrap();
    for overrides in [
        env.clone(),
        EnvOverrides {
            docker_context: Some("desktop-linux".into()),
            ..Default::default()
        },
    ] {
        let hint = check(&overrides);
        assert!(hint.contains(WISP_ENGINE_HOST));
        assert!(!hint.contains("wisp context use"));
    }
    assert!(matches!(
        context::ensure_wisp_context(dir.path()),
        Err(context::ContextError::ForeignContext { .. }),
    ));
    assert_eq!(std::fs::read(&path).unwrap(), foreign);
    std::fs::write(&path, b"invalid JSON").unwrap();
    assert!(!check(&env).contains("wisp context use"));
    let mut owned: serde_json::Value = serde_json::from_slice(foreign).unwrap();
    owned["Metadata"] = serde_json::json!({"WispManaged":true});
    std::fs::write(&path, owned.to_string()).unwrap();
    assert!(check(&env).contains("wisp context use"));
    context::ensure_wisp_context(dir.path()).unwrap();
    let list = context::list_contexts(dir.path(), &env).unwrap();
    assert!(ContextReport::from_list(&list, dir.path().to_owned(), &env).is_wisp);
    assert_eq!(std::fs::read(profile).unwrap(), selected);
}

#[test]
fn environment_overrides_of_the_context_are_warned_about() {
    let facts = Facts {
        context: Ok(ContextReport {
            name: "default".to_owned(),
            source: Source::DockerHostEnv,
            host: Some("tcp://localhost:2375".to_owned()),
            is_wisp: false,
            wisp_context_conflict: false,
            changed_from_wisp: false,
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
            "bind_mounts",
            "published_ports",
            "host_gateway",
            "windows_firewall",
            "disk",
            "wsl_settings",
        ],
    );
}
